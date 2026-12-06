//! 频道 REST。
//!
//! 这里的每个 handler 都在开头调 `require_perm`，没有任何例外。写接口
//! 一旦漏掉这个调用，就等于给所有登录用户开了后门，所以宁可重复也不
//! 抽成「看起来更优雅」的统一入口——统一入口一旦有条件分支就会有人写漏。

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_core::perm::Permissions;
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::routes::{channel_permissions, pagination, require_perm};
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/channels", get(list_channels).post(create_channel))
        .route(
            "/channels/{id}",
            get(get_channel)
                .patch(update_channel)
                .delete(delete_channel),
        )
        .route(
            "/channels/{id}/members",
            get(list_members).post(add_members),
        )
        .route(
            "/channels/{id}/members/{user_id}",
            axum::routing::delete(kick_member),
        )
        .route("/channels/{id}/overwrites", get(list_overwrites))
        .route(
            "/channels/{id}/overwrites/{target_type}/{target_id}",
            axum::routing::put(set_overwrite).delete(clear_overwrite),
        )
        .route("/channels/{id}/read", post(mark_read))
        .route("/channels/{id}/transfer", post(transfer_channel))
}

fn channel_dto(c: &im_db::models::ChannelRow, perms: Permissions) -> Value {
    json!({
        "id": c.id,
        "guild_id": c.guild_id,
        "kind": c.kind,
        "name": c.name,
        "topic": c.topic,
        "last_seq": c.last_seq,
        "created_by": c.created_by,
        "is_private": c.is_private,
        "created_at": c.created_at.timestamp_millis(),
        "permissions": perms.bits().to_string(),
    })
}

/// 频道列表 = 「我加入的」∪「我所在公会的公开频道」。
///
/// 第二个来源是后加的：在此之前，一个刚加入公会的新成员在频道列表里看不到
/// 任何公会频道——因为 `channel_members` 里没有他。这等于「公会频道必须被
/// 邀请才能发现」，和公开频道的定义矛盾。
///
/// 合并后要按 `id` 去重（自己也可能已经在 `channel_members` 里），然后逐个
/// 鉴权：公开频道也可能被 `@everyone` 的 deny 覆盖掉，不能只看 `is_private`。
///
/// # 代价
///
/// 这个接口是 O(频道数) 次权限解析。频道数上限 200，且只在客户端进入某个
/// 公会/刷新侧栏时调一次，可以接受。如果某个公会有上千个频道，这个接口必须
/// 改成「先分页取频道，再批量物化权限」——那是另一个设计，不是把这里加个
/// 缓存能解决的。
async fn list_channels(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let mut rows = repo::channels::list_for_user(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;

    let guilds = repo::guilds::list_for_user(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    for g in &guilds {
        let public = repo::channels::list_public_for_guild(state.db.pool(), g.id)
            .await
            .map_err(ApiError::from)?;
        rows.extend(public);
    }

    // 去重：同一个频道可能既在成员表里、又来自公会公开列表
    let mut seen = std::collections::HashSet::with_capacity(rows.len());
    rows.retain(|c| seen.insert(c.id));
    rows.sort_by_key(|c| std::cmp::Reverse(c.created_at));
    rows.truncate(300);

    let mut out = Vec::with_capacity(rows.len());
    for c in rows {
        let p = channel_permissions(&state, user.id, c.id).await?;
        // 看不到的频道直接不给条目，而不是给一个空壳
        if !p.contains(Permissions::VIEW_CHANNEL) {
            continue;
        }
        out.push(channel_dto(&c, p));
    }
    Ok(Json(json!({ "channels": out })))
}

#[derive(Deserialize)]
pub struct CreateChannelReq {
    pub name: String,
    pub kind: Option<String>,
    pub topic: Option<String>,
    pub guild_id: Option<Uuid>,
    /// 私有频道：`@everyone` 不打底，只有频道成员可见。
    pub is_private: Option<bool>,
}

async fn create_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<CreateChannelReq>,
) -> Result<Json<Value>, ApiError> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::bad_request("频道名须为 1–64 字符"));
    }
    let kind = req.kind.as_deref().unwrap_or("text");
    if !["text", "announcement", "dm", "group"].contains(&kind) {
        return Err(ApiError::bad_request("未知的频道类型"));
    }

    if let Some(gid) = req.guild_id {
        crate::routes::require_guild_perm(&state, user.id, gid, Permissions::MANAGE_CHANNELS)
            .await?;
    }

    let id = Uuid::now_v7();
    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let chan = repo::channels::create(
        &mut tx,
        repo::channels::NewChannel {
            id,
            guild_id: req.guild_id,
            kind,
            name,
            topic: req.topic.as_deref().unwrap_or(""),
            created_by: user.id,
            // 公告频道天然是「只读广播」，把它设成私有会让全公会看不到，
            // 与它的用途冲突，所以这里只接受显式值，不做推断。
            is_private: req.is_private.unwrap_or(false),
        },
    )
    .await
    .map_err(ApiError::from)?;

    repo::channels::add_member(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;

    if let Some(gid) = req.guild_id {
        repo::guilds::audit(
            &mut tx,
            gid,
            Some(user.id),
            "channel.create",
            Some("channel"),
            Some(&id.to_string()),
            None,
        )
        .await
        .map_err(ApiError::from)?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(channel_dto(&chan, Permissions::all())))
}

async fn get_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::VIEW_CHANNEL).await?;
    let c = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let p = channel_permissions(&state, user.id, id).await?;
    Ok(Json(channel_dto(&c, p)))
}

#[derive(Deserialize)]
pub struct UpdateChannelReq {
    pub name: Option<String>,
    pub topic: Option<String>,
    pub is_private: Option<bool>,
}

/// 改频道名 / 话题 / 可见性。
///
/// 注意：把频道从公开改成私有**不会**自动补一份成员表。切完之后只有
/// `channel_members` 里的人在，这正是「私有」的含义；管理员如果本意是
/// 「保持现状但不再允许新人看到」，需要先批量加人再切换。
async fn update_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateChannelReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_CHANNELS).await?;

    if req.name.is_none() && req.topic.is_none() && req.is_private.is_none() {
        return Err(ApiError::bad_request("没有需要更新的字段"));
    }

    let name = match req.name.as_deref() {
        None => None,
        Some(n) => {
            let n = n.trim();
            if n.is_empty() || n.chars().count() > 64 {
                return Err(ApiError::bad_request("频道名须为 1–64 字符"));
            }
            Some(n)
        }
    };
    let topic = match req.topic.as_deref() {
        None => None,
        Some(t) => {
            if t.chars().count() > 1024 {
                return Err(ApiError::bad_request("话题过长"));
            }
            Some(t)
        }
    };

    let c = repo::channels::update_channel(state.db.pool(), id, name, topic, req.is_private)
        .await
        .map_err(ApiError::from)?;
    let p = channel_permissions(&state, user.id, id).await?;
    Ok(Json(channel_dto(&c, p)))
}

/// 删频道（软删）。
///
/// 消息不删：软删只标记频道行，历史仍然可查（管理员工具、纠纷取证）。
/// 这些命令都不做物理删除，物理删除只应出现在运维脚本里。
async fn delete_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_CHANNELS).await?;

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    repo::channels::soft_delete(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    if let Some(gid) = chan.guild_id {
        let mut tx = state
            .db
            .pool()
            .begin()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
        repo::guilds::audit(
            &mut tx,
            gid,
            Some(user.id),
            "channel.delete",
            Some("channel"),
            Some(&id.to_string()),
            Some(&json!({ "name": chan.name, "kind": chan.kind })),
        )
        .await
        .map_err(ApiError::from)?;
        tx.commit()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    }

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct LimitOnly {
    pub limit: Option<i64>,
}

async fn list_members(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<LimitOnly>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::VIEW_CHANNEL).await?;
    let limit = pagination(q.limit, 50) as usize;
    let rows = repo::channels::members_of(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    let members: Vec<Value> = rows
        .into_iter()
        .take(limit)
        .map(|m| {
            json!({
                "user_id": m.user_id,
                "last_read_seq": m.last_read_seq,
                "joined_at": m.joined_at.timestamp_millis(),
                "muted_until": m.muted_until.map(|t| t.timestamp_millis()),
            })
        })
        .collect();
    Ok(Json(json!({ "members": members })))
}

#[derive(Deserialize)]
pub struct ReadReq {
    pub seq: i64,
}

/// 上报已读。
///
/// 除了更新自己的 `last_read_seq`，还要写一条 outbox 事件把已读位置广播
/// 出去——多端同步靠的就是这个：手机读完了，桌面端的未读数要跟着清零。
///
/// 顺便写 outbox 而不是直接调 Redis，是因为「已读位置更新」和「广播」
/// 必须同生共死：先广播后落库，桌面端可能收到一个服务端并不承认的位置；
/// 先落库后广播，进程在这一步崩掉就永远收不到。outbox 把两者绑在一个事务里。
async fn mark_read(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<ReadReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::VIEW_CHANNEL).await?;
    let head = repo::channels::head_seq(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    if req.seq < 0 || req.seq > head {
        return Err(ApiError::bad_request("已读位置超出频道范围"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let advanced = repo::channels::set_read_seq(&mut tx, id, user.id, req.seq)
        .await
        .map_err(ApiError::from)?;

    // 只有位置真的前进了才广播。客户端会随手重发同一个已读位置（滚动、
    // 重连、切标签页），每次都广播一遍等于把频道变成心跳洪流。
    if let Some(seq) = advanced {
        repo::outbox::enqueue(
            &mut tx,
            "channel",
            id,
            "channel.read",
            &json!({
                "type": "channel.read",
                "channel_id": id,
                "user_id": user.id,
                "seq": seq,
            }),
        )
        .await
        .map_err(ApiError::from)?;
    }

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({
        "ok": true,
        "last_read_seq": advanced.unwrap_or(req.seq),
        "advanced": advanced.is_some(),
    })))
}

// ---------------------------------------------------------------------------
// 频道成员
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct AddMembersReq {
    pub user_ids: Vec<Uuid>,
}

/// 批量把人拉进频道。
///
/// 三条约束，每条都对应一个真实故障：
/// 1. 公会下的频道只能加**公会成员**——否则可以绕过入会直接往公会频道里塞人；
/// 2. 一次最多 100 人——批量接口没有上限就是一次 DDoS 的放大面；
/// 3. 必须过 `MANAGE_MEMBERS`——只查 `VIEW_CHANNEL` 意味着任何频道成员都能拉人。
async fn add_members(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<AddMembersReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_MEMBERS).await?;

    if req.user_ids.is_empty() {
        return Err(ApiError::bad_request("user_ids 不能为空"));
    }
    if req.user_ids.len() > 100 {
        return Err(ApiError::bad_request("一次最多添加 100 人"));
    }

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    if let Some(gid) = chan.guild_id {
        let present = repo::guilds::present_members(state.db.pool(), gid, &req.user_ids)
            .await
            .map_err(ApiError::from)?;
        let missing: Vec<Uuid> = req
            .user_ids
            .iter()
            .copied()
            .filter(|u| !present.contains(u))
            .collect();
        if !missing.is_empty() {
            return Err(ApiError::bad_request(format!(
                "以下用户不是公会成员，请先让他们加入公会：{:?}",
                missing
            )));
        }
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let added = repo::channels::add_members(&mut tx, id, &req.user_ids)
        .await
        .map_err(ApiError::from)?;

    if let Some(gid) = chan.guild_id {
        repo::guilds::audit(
            &mut tx,
            gid,
            Some(user.id),
            "channel.member.add",
            Some("channel"),
            Some(&id.to_string()),
            Some(&json!({ "user_ids": req.user_ids, "added": added })),
        )
        .await
        .map_err(ApiError::from)?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true, "added": added })))
}

/// 移除成员：踢人，或自己退出。
///
/// 自己不占 `MANAGE_MEMBERS`——退出是用户对自己关系的处置，不该需要权限。
/// 但群主不能退：群聊没有转让机制，群主一走这个群就没人能管了。
async fn kick_member(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, target)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::VIEW_CHANNEL).await?;

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    // 公会下的公开频道没有「成员」概念：`@everyone` 打底，全体公会成员
    // 天然可见，删掉 `channel_members` 里的一行只影响已读位置。
    // 这种请求必须明确拒绝，而不是返回 ok——否则管理员会以为人已经被踢了，
    // 而那个人照样能读能发。
    if chan.guild_id.is_some() && !chan.is_private {
        return Err(ApiError::bad_request(
            "公开频道对全体公会成员可见，移除成员不生效；请把频道改为私有，或封禁该用户",
        ));
    }

    if target == user.id {
        if chan.created_by == Some(user.id) {
            return Err(ApiError::bad_request(
                "频道创建者不能退出；请先移交或删除频道",
            ));
        }
    } else {
        require_perm(&state, user.id, id, Permissions::MANAGE_MEMBERS).await?;
        if chan.created_by == Some(target) {
            return Err(ApiError::forbidden("不能移除频道创建者"));
        }
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    repo::channels::remove_member(&mut tx, id, target)
        .await
        .map_err(ApiError::from)?;

    if let Some(gid) = chan.guild_id {
        repo::guilds::audit(
            &mut tx,
            gid,
            Some(user.id),
            if target == user.id {
                "channel.member.leave"
            } else {
                "channel.member.kick"
            },
            Some("user"),
            Some(&target.to_string()),
            None,
        )
        .await
        .map_err(ApiError::from)?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// 频道权限覆盖
// ---------------------------------------------------------------------------

async fn list_overwrites(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::VIEW_CHANNEL).await?;
    let rows = repo::channels::overwrites_of(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|o| {
            json!({
                "target_type": o.target_type,
                "target_id": o.target_id,
                "allow": o.allow.to_string(),
                "deny": o.deny.to_string(),
            })
        })
        .collect();
    Ok(Json(json!({ "overwrites": out })))
}

#[derive(Deserialize)]
pub struct OverwriteReq {
    /// 十进制位图字符串，与 `channel_dto.permissions` 同一套编码。
    pub allow: Option<String>,
    pub deny: Option<String>,
}

fn bits_of(field: &Option<String>) -> Result<u64, ApiError> {
    match field {
        None => Ok(0),
        Some(s) if s.is_empty() => Ok(0),
        Some(s) => s
            .parse::<u64>()
            .map_err(|_| ApiError::bad_request(format!("权限位图不是合法整数：{s}"))),
    }
}

/// 设置频道级覆盖（角色或成员）。
///
/// # 这里的每一条校验都在堵一个提权路径
///
/// - **目标必须属于本公会**：否则拿到别家的 role_id 就能在自己的频道上
///   给它开洞，进而影响别家的权限解析。
/// - **不能动层级不低于自己的目标**：否则中层可以把会长的角色在某个频道里
///   deny 掉，把会长挤出去。
/// - **allow 不得超出自己的位**：这是唯一需要检查位图的方向。`deny` 是减法，
///   危害已经由上面的层级校验兜住；如果连 `deny` 都要求「自己必须有这一位」，
///   就会出现「管理员无法回收下属的某个权限，因为他自己没有那个权限」的怪事。
async fn set_overwrite(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, target_type, target_id)): Path<(Uuid, String, Uuid)>,
    Json(req): Json<OverwriteReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_CHANNELS).await?;

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let Some(gid) = chan.guild_id else {
        return Err(ApiError::bad_request("只有公会下的频道支持权限覆盖"));
    };

    let allow = crate::routes::parse_perms(bits_of(&req.allow)?)?;
    let deny = crate::routes::parse_perms(bits_of(&req.deny)?)?;

    let actor = channel_permissions(&state, user.id, id).await?;
    let actor_top = crate::routes::guild_rank(&state, user.id, gid).await?;

    match target_type.as_str() {
        "role" => {
            let role = repo::guilds::role_in_guild(state.db.pool(), gid, target_id)
                .await
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::not_found("角色不属于该公会"))?;
            if !im_core::perm::can_manage_role(actor_top, role.position) {
                return Err(ApiError::forbidden("不能修改层级不低于自己的角色"));
            }
        }
        "member" => {
            repo::guilds::member_of(state.db.pool(), gid, target_id)
                .await
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::not_found("该用户不是公会成员"))?;

            let target_top = crate::routes::guild_rank(&state, target_id, gid).await?;
            if !im_core::perm::can_manage_role(actor_top, target_top) {
                return Err(ApiError::forbidden("不能修改层级不低于自己的成员"));
            }
        }
        _ => return Err(ApiError::bad_request("target_type 只能是 role 或 member")),
    }

    if !im_core::perm::can_grant(actor, allow) {
        return Err(ApiError::forbidden("allow 里有你不具备的权限位，不能授予"));
    }

    repo::channels::set_overwrite(
        state.db.pool(),
        id,
        &target_type,
        target_id,
        allow.bits() as i64,
        deny.bits() as i64,
    )
    .await
    .map_err(ApiError::from)?;

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::guilds::audit(
        &mut tx,
        gid,
        Some(user.id),
        "channel.overwrite.set",
        Some(&target_type),
        Some(&target_id.to_string()),
        Some(&json!({ "channel_id": id, "allow": allow.bits().to_string(), "deny": deny.bits().to_string() })),
    )
    .await
    .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({
        "ok": true,
        "allow": allow.bits().to_string(),
        "deny": deny.bits().to_string(),
    })))
}

async fn clear_overwrite(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((id, target_type, target_id)): Path<(Uuid, String, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_CHANNELS).await?;
    if !["role", "member"].contains(&target_type.as_str()) {
        return Err(ApiError::bad_request("target_type 只能是 role 或 member"));
    }
    repo::channels::delete_overwrite(state.db.pool(), id, &target_type, target_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct TransferChannelReq {
    pub new_owner_id: Uuid,
}

/// 转让频道创建者（群主）。
///
/// 只对**不挂公会**的频道有效。公会频道的管理权来自公会角色，`created_by`
/// 纯属审计字段——转让它不会改变任何人的权限，所以直接拒绝，免得管理员
/// 以为转让成功、结果新人什么都管不了。
async fn transfer_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(req): Json<TransferChannelReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, id, Permissions::MANAGE_CHANNELS).await?;

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    if chan.guild_id.is_some() {
        return Err(ApiError::bad_request(
            "公会频道没有群主概念，权限来自公会角色；请改用公会角色分配",
        ));
    }
    if chan.created_by != Some(user.id) {
        return Err(ApiError::forbidden("只有频道创建者可以转让"));
    }
    if req.new_owner_id == user.id {
        return Err(ApiError::bad_request("不能转让给自己"));
    }

    // 新群主必须已经在频道里：否则「转让」会顺带把陌生人拉进一个私聊。
    // 这比「转让即入群」更符合直觉——加人是另一个显式动作。
    let is_member = repo::channels::is_member(state.db.pool(), id, req.new_owner_id)
        .await
        .map_err(ApiError::from)?;
    if !is_member {
        return Err(ApiError::bad_request("新群主必须是频道成员"));
    }

    repo::guilds::transfer_channel_owner(state.db.pool(), id, user.id, req.new_owner_id)
        .await
        .map_err(ApiError::from)?;

    let chan = repo::channels::get(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;
    let p = channel_permissions(&state, user.id, id).await?;
    Ok(Json(channel_dto(&chan, p)))
}
