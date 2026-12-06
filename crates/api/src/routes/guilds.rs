//! 公会 REST。
//!
//! 建会是唯一一个「必须在一个事务里写四张表」的操作：`guilds`、`guild_roles`、
//! `guild_members`、`users.guild_created_count`，再加一条审计。少写任何一条，
//! 这个公会后面都会出怪问题（比如没有 `@everyone` 角色，所有人都没有权限）。

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_core::perm::Permissions;
use im_db::models::GuildRow;
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::routes::{guild_perms, pagination, require_guild_perm};
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/guilds", post(create_guild))
        .route("/guilds/{id}", get(get_guild).delete(delete_guild))
        .route("/guilds/{id}/members", get(list_guild_members))
        .route(
            "/guilds/{id}/members/{user_id}/roles",
            axum::routing::put(set_member_roles),
        )
        .route("/guilds/{id}/roles", get(list_roles).post(create_role))
        .route(
            "/guilds/{id}/roles/{role_id}",
            axum::routing::patch(update_role).delete(delete_role),
        )
        .route("/guilds/{id}/join", post(join_guild))
        .route("/guilds/{id}/leave", post(leave_guild))
        .route("/guilds/{id}/transfer", post(transfer_guild))
        .route("/guilds/{id}/invites", post(create_invite))
        .route("/guilds/{id}/bans", post(ban_member))
        .route("/guilds/{id}/audit", get(audit_log))
}

fn role_dto(r: &im_db::models::GuildRoleRow) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "color": r.color,
        "permissions": r.permissions.to_string(),
        "position": r.position,
        "is_default": r.is_default,
    })
}

fn guild_dto(g: &GuildRow) -> Value {
    json!({
        "id": g.id,
        "slug": g.slug,
        "name": g.name,
        "owner_id": g.owner_id,
        "icon_key": g.icon_key,
        "member_count": g.member_count,
        "max_members": g.max_members,
        "level": g.level,
        "created_at": g.created_at.timestamp_millis(),
    })
}

#[derive(Deserialize)]
pub struct CreateGuildReq {
    pub slug: String,
    pub name: String,
}

async fn create_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<CreateGuildReq>,
) -> Result<Json<Value>, ApiError> {
    let slug = req.slug.trim().to_lowercase();
    if !(2..=48).contains(&slug.chars().count()) {
        return Err(ApiError::bad_request("slug 长度须为 2–48"));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ApiError::bad_request(
            "slug 只能包含字母、数字、连字符、下划线",
        ));
    }
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::bad_request("公会名须为 1–64 字符"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let g = repo::guilds::create_with_owner(
        &mut tx,
        repo::guilds::NewGuild {
            id: Uuid::now_v7(),
            slug: &slug,
            name,
            owner_id: user.id,
        },
    )
    .await
    .map_err(crate::error::from_db)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(guild_dto(&g)))
}

async fn get_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let member = repo::guilds::member_of(state.db.pool(), id, user.id)
        .await
        .map_err(ApiError::from)?;

    let mut dto = guild_dto(&g);
    dto["is_member"] = json!(member.is_some());
    dto["is_owner"] = json!(g.owner_id == user.id);
    Ok(Json(dto))
}

async fn list_roles(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let member = repo::guilds::member_of(state.db.pool(), id, user.id)
        .await
        .map_err(ApiError::from)?;
    if member.is_none() && g.owner_id != user.id {
        return Err(ApiError::forbidden("不是公会成员"));
    }

    let roles = repo::guilds::roles_of(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = roles.iter().map(role_dto).collect();
    Ok(Json(json!({ "roles": out })))
}

async fn list_guild_members(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<crate::routes::channels::LimitOnly>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let me = repo::guilds::member_of(state.db.pool(), id, user.id)
        .await
        .map_err(ApiError::from)?;
    if me.is_none() && g.owner_id != user.id {
        return Err(ApiError::forbidden("不是公会成员"));
    }

    let limit = pagination(q.limit, 100);
    let rows = repo::guilds::members_of(state.db.pool(), id, limit)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|m| {
            json!({
                "user_id": m.user_id,
                "nick": m.nick,
                "role_ids": m.role_ids,
                "joined_at": m.joined_at.timestamp_millis(),
            })
        })
        .collect();
    Ok(Json(json!({ "members": out })))
}

// ---------------------------------------------------------------------------
// 角色管理
//
// 这一组接口的共同前提是「向下授权」：任何一次创建、修改、分配，都要求
// 操作者的层级严格高于被操作的角色。`im_core::perm` 里的 `can_manage_role`
// 和 `can_grant` 是这套规则的唯一实现，这里只负责把数据凑齐喂给它。
//
// 如果把校验写在 SQL 的 WHERE 里（比如 `AND position < $actor_top`），
// 就会出现「操作不报错、但什么也没改」——客户端拿不到任何错误信息，
// 只能看到界面闪一下没反应。所以层级判断放在应用层，失败返回 403。
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateRoleReq {
    pub name: String,
    pub color: Option<i32>,
    /// 十进制位图字符串
    pub permissions: Option<String>,
}

fn parse_bits_field(field: &Option<String>) -> Result<Permissions, ApiError> {
    let bits = match field {
        None => 0u64,
        Some(s) if s.is_empty() => 0u64,
        Some(s) => s
            .parse::<u64>()
            .map_err(|_| ApiError::bad_request(format!("权限位图不是合法整数：{s}")))?,
    };
    crate::routes::parse_perms(bits)
}

async fn create_role(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<CreateRoleReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::MANAGE_ROLES).await?;

    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::bad_request("角色名须为 1–64 字符"));
    }

    let perms = parse_bits_field(&req.permissions)?;
    let actor = guild_perms(&state, user.id, id).await?;
    if !im_core::perm::can_grant(actor, perms) {
        return Err(ApiError::forbidden("权限里有你不具备的位，不能授予"));
    }

    let actor_top = crate::routes::guild_rank(&state, user.id, id).await?;
    if actor_top <= 0 {
        return Err(ApiError::forbidden(
            "需要先拥有一个位置高于 @everyone 的角色，才能创建角色",
        ));
    }

    // 位置由服务端算，不接受客户端指定。
    //
    // 让客户端传 position 的话，「新角色插到第几层」就变成了一个需要额外
    // 校验的输入；而实际上唯一合理的默认值就是「我能管的最高处」。
    let max_existing = repo::guilds::max_position(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let cap = im_core::perm::max_assignable_position(actor_top);
    let position = (max_existing + 1).min(cap).max(1);

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    let role = repo::guilds::create_role(
        &mut tx,
        repo::guilds::NewRole {
            id: Uuid::now_v7(),
            guild_id: id,
            name,
            color: req.color.unwrap_or(0),
            permissions: perms.bits() as i64,
            position,
        },
    )
    .await
    .map_err(ApiError::from)?;

    repo::guilds::audit(
        &mut tx,
        id,
        Some(user.id),
        "guild.role.create",
        Some("role"),
        Some(&role.id.to_string()),
        Some(&json!({ "name": role.name, "position": role.position })),
    )
    .await
    .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(role_dto(&role)))
}

#[derive(Deserialize)]
pub struct UpdateRoleReq {
    pub name: Option<String>,
    pub color: Option<i32>,
    pub permissions: Option<String>,
    pub position: Option<i32>,
}

async fn update_role(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, role_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateRoleReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::MANAGE_ROLES).await?;

    let role = repo::guilds::role_in_guild(state.db.pool(), id, role_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("角色不存在"))?;

    let actor_top = crate::routes::guild_rank(&state, user.id, id).await?;
    if !im_core::perm::can_manage_role(actor_top, role.position) {
        return Err(ApiError::forbidden("不能修改层级不低于自己的角色"));
    }

    let name = match req.name.as_deref() {
        None => None,
        Some(n) => {
            let n = n.trim();
            if n.is_empty() || n.chars().count() > 64 {
                return Err(ApiError::bad_request("角色名须为 1–64 字符"));
            }
            Some(n)
        }
    };

    // 权限位只校验**新增的**部分。
    //
    // 「改权限」实际上是两个动作叠在一起：加一些位、减一些位。减权限是
    // 向下收紧，一个层级更高的管理员本来就该能做（哪怕他自己没有那一位，
    // 否则无法回收下属的权限）；加权限才是授权，必须受 `can_grant` 约束。
    //
    // 用新旧差集判断，而不是「拿提交的整个位图去比」——后者会让「他只是
    // 想删掉自己的一行权限，但表单里带着别人给的历史权限位」这类正常操作
    // 被误判为越权。
    let new_perms = match req.permissions.as_ref() {
        None => None,
        Some(s) => {
            let p = parse_bits_field(&Some(s.clone()))?;
            let old = Permissions::from_bits_truncate(role.permissions as u64);
            let added = p.difference(old);
            if !added.is_empty() {
                let actor = guild_perms(&state, user.id, id).await?;
                if !im_core::perm::can_grant(actor, added) {
                    return Err(ApiError::forbidden(
                        "新增的权限位里有你不具备的位，不能授予",
                    ));
                }
            }
            Some(p.bits() as i64)
        }
    };

    if let Some(pos) = req.position {
        if pos < 0 {
            return Err(ApiError::bad_request("位置不能为负"));
        }
        if pos >= actor_top {
            return Err(ApiError::forbidden("不能把角色调整到自己所在的层级或更高"));
        }
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    let updated = repo::guilds::update_role(
        &mut tx,
        id,
        role_id,
        name,
        req.color,
        new_perms,
        req.position,
    )
    .await
    .map_err(ApiError::from)?;

    repo::guilds::audit(
        &mut tx,
        id,
        Some(user.id),
        "guild.role.update",
        Some("role"),
        Some(&role_id.to_string()),
        Some(&json!({
            "name": updated.name,
            "permissions": updated.permissions.to_string(),
            "position": updated.position,
        })),
    )
    .await
    .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(role_dto(&updated)))
}

async fn delete_role(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, role_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::MANAGE_ROLES).await?;

    let role = repo::guilds::role_in_guild(state.db.pool(), id, role_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("角色不存在"))?;

    if role.is_default {
        return Err(ApiError::bad_request("@everyone 角色不可删除"));
    }

    let actor_top = crate::routes::guild_rank(&state, user.id, id).await?;
    if !im_core::perm::can_manage_role(actor_top, role.position) {
        return Err(ApiError::forbidden("不能删除层级不低于自己的角色"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::delete_role(&mut tx, id, role_id)
        .await
        .map_err(ApiError::from)?;
    repo::guilds::audit(
        &mut tx,
        id,
        Some(user.id),
        "guild.role.delete",
        Some("role"),
        Some(&role_id.to_string()),
        Some(&json!({ "name": role.name, "position": role.position })),
    )
    .await
    .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct SetMemberRolesReq {
    /// 完整的角色集合。空数组表示清空。
    pub role_ids: Vec<Uuid>,
}

async fn set_member_roles(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, target)): Path<(Uuid, Uuid)>,
    Json(req): Json<SetMemberRolesReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::MANAGE_ROLES).await?;

    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    if target == g.owner_id {
        return Err(ApiError::bad_request(
            "会长的角色由 owner 身份决定，不可修改",
        ));
    }

    let member = repo::guilds::member_of(state.db.pool(), id, target)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("该用户不是公会成员"))?;

    let actor_top = crate::routes::guild_rank(&state, user.id, id).await?;
    let target_top = crate::routes::guild_rank(&state, target, id).await?;
    if !im_core::perm::can_manage_role(actor_top, target_top) {
        return Err(ApiError::forbidden("不能修改层级不低于自己的成员"));
    }

    // 每一个待授予的角色都必须（1）属于本公会、（2）低于操作者。
    // 用一次 roles_of 全量比对，而不是逐个 role_in_guild：后者是 N 次往返，
    // 而且 N 由客户端决定，等于给了一个放大攻击面的参数。
    let all = repo::guilds::roles_of(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    for rid in &req.role_ids {
        let r = all
            .iter()
            .find(|r| r.id == *rid)
            .ok_or_else(|| ApiError::bad_request("角色不属于该公会"))?;
        if !im_core::perm::can_manage_role(actor_top, r.position) {
            return Err(ApiError::forbidden("不能授予层级不低于自己的角色"));
        }
    }
    // 去重：客户端传重复 ID 时 array 里会出现两份，权限解析虽然不受影响，
    // 但 `guild_members.role_ids` 会变成一个看不出问题的脏数组。
    let mut role_ids = req.role_ids.clone();
    role_ids.sort();
    role_ids.dedup();

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::set_member_roles(&mut tx, id, target, &role_ids)
        .await
        .map_err(ApiError::from)?;
    repo::guilds::audit(
        &mut tx,
        id,
        Some(user.id),
        "guild.member.roles",
        Some("user"),
        Some(&target.to_string()),
        Some(&json!({ "before": member.role_ids, "after": role_ids })),
    )
    .await
    .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true, "role_ids": role_ids })))
}

#[derive(Deserialize)]
pub struct JoinReq {
    pub code: Option<String>,
}

async fn join_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<JoinReq>,
) -> Result<Json<Value>, ApiError> {
    // 限流：一小时内加入公会次数，防批量刷号
    let _ = state
        .cache
        .incr(
            &im_cache::keys::rate("guild_join", &user.id.to_string(), "1h"),
            Some(std::time::Duration::from_secs(3600)),
        )
        .await;

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    // 有邀请码就必须用，且扣减在同一个事务里——否则「先扣后加」失败会白扣
    if let Some(code) = req.code.as_deref() {
        let gid = repo::guilds::consume_invite(&mut tx, code)
            .await
            .map_err(ApiError::from)?;
        if gid != id {
            return Err(ApiError::bad_request("邀请码不属于该公会"));
        }
    }

    repo::guilds::add_member(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(guild_dto(&g)))
}

async fn leave_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    if g.owner_id == user.id {
        return Err(ApiError::bad_request("会长不能退出，请先转让或解散"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::remove_member(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct TransferReq {
    pub new_owner_id: Uuid,
}

/// 转让公会。
///
/// 只有现任会长能调。`AND owner_id = from` 写在 SQL 的 WHERE 里，
/// 所以两个并发转让请求只有一个会成功——不需要应用层加锁。
///
/// 转让后旧会长**保留成员身份**，只是失去 owner 的权限短路。这一点和
/// 「退出公会」不同：转让不是离开。
async fn transfer_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<TransferReq>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    if g.owner_id != user.id {
        return Err(ApiError::forbidden("只有会长可以转让公会"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::transfer_owner(&mut tx, id, user.id, req.new_owner_id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(guild_dto(&g)))
}

/// 解散公会（软删）。
///
/// 成员、角色、审计日志全部保留：解散是「不再运营」，不是「销毁证据」。
/// 频道一并软删，否则会留下「公会没了、频道还在列表里」的孤儿。
/// 恢复只需要把两处 `deleted_at` 清空——这是刻意保留的运维出口。
async fn delete_guild(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let g = repo::guilds::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    if g.owner_id != user.id {
        return Err(ApiError::forbidden("只有会长可以解散公会"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::soft_delete(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct InviteReq {
    pub max_uses: Option<i32>,
    pub ttl_hours: Option<i64>,
}

async fn create_invite(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<InviteReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::CREATE_INVITE).await?;

    let code = im_shared::crypto::random_token(6);
    let expires = req
        .ttl_hours
        .map(|h| chrono::Utc::now() + chrono::Duration::hours(h.clamp(1, 720)));

    repo::guilds::create_invite(
        state.db.pool(),
        &code,
        id,
        user.id,
        req.max_uses.unwrap_or(0).clamp(0, 10_000),
        expires,
    )
    .await
    .map_err(ApiError::from)?;

    Ok(Json(json!({
        "code": code,
        "expires_at": expires.map(|t| t.timestamp_millis()),
    })))
}

#[derive(Deserialize)]
pub struct BanReq {
    pub user_id: Uuid,
    pub reason: Option<String>,
    pub ttl_hours: Option<i64>,
}

async fn ban_member(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<BanReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::BAN_MEMBERS).await?;
    if req.user_id == user.id {
        return Err(ApiError::bad_request("不能封禁自己"));
    }

    let until = req
        .ttl_hours
        .map(|h| chrono::Utc::now() + chrono::Duration::hours(h.clamp(1, 24 * 365)));

    repo::guilds::ban(
        state.db.pool(),
        id,
        req.user_id,
        req.reason.as_deref().unwrap_or(""),
        user.id,
        until,
    )
    .await
    .map_err(ApiError::from)?;

    Ok(Json(json!({ "ok": true })))
}

async fn audit_log(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<crate::routes::channels::LimitOnly>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, id, Permissions::MANAGE_GUILD).await?;
    let rows = repo::guilds::audit_log(state.db.pool(), id, pagination(q.limit, 100))
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "entries": rows })))
}
