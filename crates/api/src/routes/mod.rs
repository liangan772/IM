//! 路由树与共享的鉴权辅助函数。
//!
//! `require_perm` 是**所有**写操作的第一行。它不做 IO 之外的事：一次查询
//! 取齐权限输入，交给 `im_core::perm::resolve` 纯函数算，再比对所需权限位。
//! 之所以不用中间件，是因为不同接口需要的权限位不同，中间件只能在路径上
//! 硬编码，改一次漏一次。

pub mod admin;
pub mod admin_console;
pub mod auth;
pub mod certs;
pub mod channels;
pub mod guilds;
pub mod health;
pub mod messages;
pub mod posts;
pub mod uploads;

use axum::Router;
use uuid::Uuid;

use im_core::perm::{self, PermCtx, Permissions};
use im_db::repo;

use crate::state::Ctx;

pub fn router() -> Router<Ctx> {
    Router::new()
        .merge(health::routes())
        .merge(auth::routes())
        .merge(channels::routes())
        .merge(messages::routes())
        .merge(guilds::routes())
        .merge(certs::routes())
        .merge(posts::routes())
        .merge(admin::routes())
        .merge(admin_console::routes())
        .merge(uploads::routes())
}

/// 解析某人在某频道的最终权限位图。
///
/// DM / 群聊这类不挂公会的频道：只要是成员就按成员权限处理，owner 概念
/// 不存在。挂公会的频道：`@everyone` 打底 → 角色并集 → 角色覆盖 → 成员覆盖
/// → owner/ADMINISTRATOR 短路，顺序由 `im_core::perm::resolve` 单测保证。
pub async fn channel_permissions(
    state: &Ctx,
    user_id: Uuid,
    channel_id: Uuid,
) -> Result<Permissions, crate::ApiError> {
    repo::channels::permissions_for(state.db.pool(), channel_id, user_id)
        .await
        .map_err(crate::ApiError::from)
}

/// 检查权限位。缺权限返回 403，而不是 404——这个项目里频道 ID 不是秘密，
/// 藏起来只会让排障变难。
pub async fn require_perm(
    state: &Ctx,
    user_id: Uuid,
    channel_id: Uuid,
    need: Permissions,
) -> Result<(), crate::ApiError> {
    let p = channel_permissions(state, user_id, channel_id).await?;
    if p.contains(need) {
        Ok(())
    } else {
        Err(crate::ApiError::forbidden("缺少所需权限"))
    }
}

/// 检查公会内权限（不针对具体频道，用 `@everyone` + 角色并集）。
pub async fn require_guild_perm(
    state: &Ctx,
    user_id: Uuid,
    guild_id: Uuid,
    need: Permissions,
) -> Result<(), crate::ApiError> {
    let p = guild_perms(state, user_id, guild_id).await?;
    if p.contains(need) {
        Ok(())
    } else {
        Err(crate::ApiError::forbidden("缺少所需权限"))
    }
}

/// 算出某人在公会内的权限位图（不含频道覆盖）。
///
/// 与 `channel_permissions` 的区别：后者把频道覆盖也算进去，用于「能不能
/// 在这个频道发言」；这里只算公会层的角色并集，用于「能不能管理角色/
/// 建频道」这类公会级动作。两套不能混用——频道覆盖不应该影响公会管理权。
pub async fn guild_perms(
    state: &Ctx,
    user_id: Uuid,
    guild_id: Uuid,
) -> Result<Permissions, crate::ApiError> {
    let guild = repo::guilds::get(state.db.pool(), guild_id)
        .await
        .map_err(crate::ApiError::from)?;
    if guild.owner_id == user_id {
        return Ok(Permissions::all());
    }

    let member = repo::guilds::member_of(state.db.pool(), guild_id, user_id)
        .await
        .map_err(crate::ApiError::from)?
        .ok_or_else(|| crate::ApiError::forbidden("不是公会成员"))?;

    let roles = repo::guilds::roles_of(state.db.pool(), guild_id)
        .await
        .map_err(crate::ApiError::from)?;

    let everyone = roles
        .iter()
        .find(|r| r.is_default)
        .map(|r| Permissions::from_bits_truncate(r.permissions as u64))
        .unwrap_or_default();

    let held: Vec<Permissions> = roles
        .iter()
        .filter(|r| member.role_ids.contains(&r.id))
        .map(|r| Permissions::from_bits_truncate(r.permissions as u64))
        .collect();

    let ctx = PermCtx {
        is_owner: false,
        everyone,
        member_roles: held,
        role_overwrites: Vec::new(),
        member_overwrite: None,
    };
    Ok(perm::resolve(&ctx))
}

/// 解析分页参数。`limit` 上限 200：再大就是在拿 API 当导出工具用。
pub fn pagination(limit: Option<i64>, default: i64) -> i64 {
    limit.unwrap_or(default).clamp(1, 200)
}

/// 某人在公会内的层级（`guild_roles.position` 的最大值）。
///
/// 这是**提权防护的输入**，不是展示字段：改角色、删角色、设频道覆盖、
/// 调整角色位置，每一处都要先问「他的层级够不够动这个目标」。
///
/// 返回 `i32::MAX` 表示公会拥有者；返回 `NO_RANK` 表示没有任何角色。
pub async fn guild_rank(
    state: &Ctx,
    user_id: Uuid,
    guild_id: Uuid,
) -> Result<i32, crate::ApiError> {
    let guild = repo::guilds::get(state.db.pool(), guild_id)
        .await
        .map_err(crate::ApiError::from)?;
    if guild.owner_id == user_id {
        return Ok(i32::MAX);
    }

    let member = repo::guilds::member_of(state.db.pool(), guild_id, user_id)
        .await
        .map_err(crate::ApiError::from)?
        .ok_or_else(|| crate::ApiError::forbidden("不是公会成员"))?;

    let roles = repo::guilds::roles_of(state.db.pool(), guild_id)
        .await
        .map_err(crate::ApiError::from)?;

    let held: Vec<i32> = roles
        .iter()
        .filter(|r| member.role_ids.contains(&r.id))
        .map(|r| r.position)
        .collect();

    Ok(perm::top_position(false, &held))
}

/// 解析权限位图。同时要求**每个位都必须是已知的**——用 `from_bits_truncate`
/// 会把 `1 << 40` 这种未知位悄悄丢掉，客户端以为设成功了，实际没生效。
pub fn parse_perms(bits: u64) -> Result<Permissions, crate::ApiError> {
    Permissions::from_bits(bits).ok_or_else(|| crate::ApiError::bad_request("权限位图包含未知位"))
}

#[cfg(test)]
mod tests {
    /// 构建整张路由表。
    ///
    /// matchit 在插入冲突路由时直接 panic（比如 `/messages/{seq}` 和
    /// `/messages/foo` 同时存在且不能被静态优先规则消解）。这个测试把
    /// 「加一个接口导致进程启动即崩」提前到 `cargo test` 阶段。
    ///
    /// 它不需要数据库：`Router<Ctx>` 只是路由表，`with_state` 才需要状态。
    #[test]
    fn route_table_has_no_conflicts() {
        let _ = super::router();
    }

    /// 静态段必须优先于参数段：`/messages/search` 不能被 `/messages/{seq}` 吃掉。
    /// 这里用一个最直接的探针——如果 matchit 认为两者冲突，上面那个测试就会 panic。
    #[test]
    fn permission_bits_are_strictly_parsed() {
        assert!(super::parse_perms(0).is_ok());
        assert!(super::parse_perms(1 << 0).is_ok());
        // 1 << 40 不是任何已知权限位
        assert!(super::parse_perms(1 << 40).is_err());
    }
}
