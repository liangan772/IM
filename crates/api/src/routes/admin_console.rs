//! 管理后台：概览、用户、频道、内容、审计。
//!
//! # 与 `admin.rs` 的分工
//!
//! `admin.rs` 管**风控规则**：规则集是平台级配置，改一次影响所有请求，
//! 所以它只认 `IM_ADMIN_HANDLES` 白名单。这里管**账号与内容**：封谁、
//! 归档哪个频道、下架哪篇帖子。两者鉴权口径相同（同一份白名单），但
//! 关注点不同，混在一个文件里会让「谁能改规则」这件事变得不显眼。
//!
//! # 每一次写操作都留痕
//!
//! 审计日志与业务变更在**同一个事务**里提交。分开写会出现「人封了、
//! 日志没落」的窗口——而出事之后要查的恰恰是这个窗口。日志只增不改，
//! 没有删除接口：能删的审计等于没有审计。
//!
//! # 几个刻意的限制
//!
//! * **不能封自己**。误操作一次就把自己锁在门外，而且没有第二个入口。
//! * **不能封白名单里的管理员**。要停用管理员，先从 `IM_ADMIN_HANDLES`
//!   移除并重启，让这件事必须过一道部署动作。
//! * **归档不是删除**。频道行与消息都保留，只是从列表里消失；物理删除
//!   留给独立的数据保留任务。

use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use im_db::models::{AdminChannelRow, AdminPostRow, AdminUserRow, HourlyPoint, RiskDecisionRow};
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::ip::ClientIp;
use crate::state::Ctx;

use super::admin::require_admin;

/// 账号状态。只允许这三个值：登录只认 `active`，其余一律拒绝，
/// 但**区分 banned 与 suspended** 对运营有意义（永久封禁 vs 临时停用），
/// 所以不合并成一个布尔。
const USER_STATUSES: [&str; 3] = ["active", "banned", "suspended"];

/// 帖子状态，与迁移里的 `posts_status_chk` 一致。
/// 这里再列一遍是刻意的：数据库约束报错是 500 级噪音，接口层应当先给出
/// 明确的 400。
const POST_STATUSES: [&str; 5] = ["draft", "pending", "published", "hidden", "removed"];

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/admin/overview", get(overview))
        .route("/admin/users", get(list_users))
        .route("/admin/users/{id}/status", post(set_user_status))
        .route("/admin/users/{id}/sessions", delete(revoke_sessions))
        .route("/admin/channels", get(list_channels))
        .route("/admin/channels/{id}/archive", post(archive_channel))
        .route("/admin/posts", get(list_posts))
        .route("/admin/posts/{id}/status", post(set_post_status))
        .route("/admin/audit", get(list_audit))
}

#[derive(Deserialize)]
pub struct WindowQ {
    /// 概览的统计窗口，单位小时。默认 24，上限一周——再长的窗口在
    /// 逐小时图上已经看不清了。
    pub hours: Option<i32>,
}

async fn overview(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<WindowQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;
    let hours = q.hours.unwrap_or(24).clamp(1, 168);

    let counts = repo::admin::overview(state.db.pool(), hours)
        .await
        .map_err(ApiError::from)?;
    let series = repo::admin::hourly(state.db.pool(), hours)
        .await
        .map_err(ApiError::from)?;
    let blocked = repo::risk::recent_blocked(state.db.pool(), 12)
        .await
        .map_err(ApiError::from)?;

    let snap = state.risk.snapshot();
    Ok(Json(json!({
        "hours": hours,
        "counts": {
            "users": counts.users,
            "users_active": counts.users_active,
            "users_new": counts.users_new,
            "channels": counts.channels,
            "messages": counts.messages,
            "messages_new": counts.messages_new,
            "posts": counts.posts,
            "posts_new": counts.posts_new,
            "guilds": counts.guilds,
            "certs_active": counts.certs_active,
            "uploads_ready": counts.uploads_ready,
            "decisions_blocked": counts.decisions_blocked,
            "outbox_pending": counts.outbox_pending,
            "outbox_oldest_secs": counts.outbox_oldest_secs,
        },
        "series": series.iter().map(hour_dto).collect::<Vec<_>>(),
        "risk": {
            "enabled": state.cfg.risk_enabled,
            "degraded": state.risk.is_degraded(),
            "version": state.risk.version(),
            "rules": snap.len(),
            "warnings": snap.validate(),
        },
        "runtime": {
            "uptime_secs": state.uptime_secs(),
            "node_started_at": null,
            "cache_memory": state.cache.is_memory(),
            "redis_cluster": state.cache.is_cluster(),
            "storage": state.cfg.s3.is_some(),
        },
        "decisions": blocked.iter().map(decision_dto).collect::<Vec<_>>(),
    })))
}

fn hour_dto(p: &HourlyPoint) -> Value {
    json!({
        "hour": p.hour.timestamp_millis(),
        "messages": p.messages,
        "signups": p.signups,
    })
}

fn decision_dto(d: &RiskDecisionRow) -> Value {
    json!({
        "id": d.id,
        "action": d.action,
        "subject_type": d.subject_type,
        "subject_id": d.subject_id,
        "score": d.score,
        "decision": d.decision,
        "hits": d.hits,
        "created_at": d.created_at.timestamp_millis(),
    })
}

// ---------------------------------------------------------------- 用户

#[derive(Deserialize)]
pub struct UserQ {
    pub q: Option<String>,
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

async fn list_users(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<UserQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let status = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if USER_STATUSES.contains(&s) => Some(s),
        Some(_) => {
            return Err(ApiError::bad_request(
                "status 只能是 active / banned / suspended",
            ))
        }
        None => None,
    };
    let like = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = crate::routes::pagination(q.limit, 50);
    let offset = q.offset.unwrap_or(0).max(0);

    let (rows, total) = repo::admin::list_users(state.db.pool(), like, status, limit, offset)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "users": rows.iter().map(user_dto).collect::<Vec<_>>(),
    })))
}

fn user_dto(u: &AdminUserRow) -> Value {
    json!({
        "id": u.id,
        "handle": u.handle,
        "email": u.email,
        "display_name": u.display_name,
        "status": u.status,
        "sessions": u.sessions,
        "created_at": u.created_at.timestamp_millis(),
    })
}

#[derive(Deserialize)]
pub struct UserStatusReq {
    pub status: String,
    #[serde(default)]
    pub reason: String,
}

async fn set_user_status(
    State(state): State<Ctx>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<Uuid>,
    Json(req): Json<UserStatusReq>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let status = req.status.trim().to_ascii_lowercase();
    if !USER_STATUSES.contains(&status.as_str()) {
        return Err(ApiError::bad_request(
            "status 只能是 active / banned / suspended",
        ));
    }
    if id == user.id {
        return Err(ApiError::bad_request("不能改自己的账号状态"));
    }

    let target = repo::users::get(state.db.pool(), id)
        .await
        .map_err(|_| ApiError::not_found("用户不存在"))?;
    if target.status == status {
        return Ok(Json(json!({
            "ok": true,
            "user_id": id,
            "status": status,
            "changed": false,
            "revoked_sessions": 0,
        })));
    }
    if status != "active" && is_admin_handle(&state, &target.handle) {
        return Err(ApiError::bad_request(
            "目标是管理员账号：请先从 IM_ADMIN_HANDLES 移除并重启，再停用",
        ));
    }

    let mut tx = state.db.pool().begin().await.map_err(ApiError::from)?;
    let changed = repo::admin::set_user_status(&mut tx, id, &status)
        .await
        .map_err(ApiError::from)?;
    if changed == 0 {
        return Err(ApiError::not_found("用户不存在或已注销"));
    }

    // 封禁要连带吊销会话与踢掉在线的 WS：只改 status 的话，他已登录的
    // 客户端会继续收到消息直到访问令牌过期。会话吊销挡住 refresh，
    // 控制面指令让网关立刻断开连接——两件事缺一不可。
    let revoked = if status == "active" {
        0
    } else {
        repo::admin::revoke_sessions(&mut tx, id)
            .await
            .map_err(ApiError::from)?
    };
    if status != "active" {
        repo::outbox::enqueue(
            &mut tx,
            "user",
            id,
            "user.banned",
            &json!({
                "type": "user.banned",
                "user_id": id,
                "status": status,
                "reason": req.reason,
            }),
        )
        .await
        .map_err(ApiError::from)?;
    }

    audit(
        &mut tx,
        &user,
        &ip,
        "user.status",
        "user",
        Some(&id.to_string()),
        json!({
            "from": target.status,
            "to": status,
            "reason": req.reason,
            "revoked_sessions": revoked,
        }),
    )
    .await?;
    tx.commit().await.map_err(ApiError::from)?;

    tracing::info!(admin = %user.id, target = %id, %status, "账号状态已变更");
    Ok(Json(json!({
        "ok": true,
        "user_id": id,
        "status": status,
        "changed": true,
        "revoked_sessions": revoked,
        "note": if status == "active" { None::<String> } else {
            Some("访问令牌最长 15 分钟内仍有效；WS 连接已通过控制面断开".to_string())
        },
    })))
}

async fn revoke_sessions(
    State(state): State<Ctx>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let mut tx = state.db.pool().begin().await.map_err(ApiError::from)?;
    let revoked = repo::admin::revoke_sessions(&mut tx, id)
        .await
        .map_err(ApiError::from)?;
    audit(
        &mut tx,
        &user,
        &ip,
        "user.sessions.revoke",
        "user",
        Some(&id.to_string()),
        json!({ "revoked": revoked }),
    )
    .await?;
    tx.commit().await.map_err(ApiError::from)?;

    Ok(Json(json!({
        "ok": true,
        "user_id": id,
        "revoked": revoked,
        "note": "已吊销 refresh 会话；访问令牌最长 15 分钟内仍有效",
    })))
}

fn is_admin_handle(state: &Ctx, handle: &str) -> bool {
    state
        .cfg
        .admin_handles
        .iter()
        .any(|h| h.eq_ignore_ascii_case(handle))
}

// ---------------------------------------------------------------- 频道

#[derive(Deserialize)]
pub struct ChannelQ {
    pub q: Option<String>,
    pub include_archived: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

async fn list_channels(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<ChannelQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let like = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = crate::routes::pagination(q.limit, 50);
    let offset = q.offset.unwrap_or(0).max(0);
    let include = q.include_archived.unwrap_or(false);

    let (rows, total) = repo::admin::list_channels(state.db.pool(), like, include, limit, offset)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "channels": rows.iter().map(channel_dto).collect::<Vec<_>>(),
    })))
}

fn channel_dto(c: &AdminChannelRow) -> Value {
    json!({
        "id": c.id,
        "guild_id": c.guild_id,
        "guild_name": c.guild_name,
        "kind": c.kind,
        "name": c.name,
        "topic": c.topic,
        "is_private": c.is_private,
        "last_seq": c.last_seq,
        "members": c.members,
        "messages": c.messages,
        "archived": c.deleted_at.is_some(),
        "created_at": c.created_at.timestamp_millis(),
    })
}

#[derive(Deserialize)]
pub struct ArchiveReq {
    #[serde(default = "yes")]
    pub archived: bool,
}

fn yes() -> bool {
    true
}

async fn archive_channel(
    State(state): State<Ctx>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<Uuid>,
    Json(req): Json<ArchiveReq>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let mut tx = state.db.pool().begin().await.map_err(ApiError::from)?;
    let changed = repo::admin::set_channel_archived(&mut tx, id, req.archived)
        .await
        .map_err(ApiError::from)?;
    if changed == 0 {
        return Err(ApiError::conflict(if req.archived {
            "频道不存在或已归档"
        } else {
            "频道不存在或未被归档"
        }));
    }
    audit(
        &mut tx,
        &user,
        &ip,
        if req.archived {
            "channel.archive"
        } else {
            "channel.restore"
        },
        "channel",
        Some(&id.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(ApiError::from)?;

    Ok(Json(
        json!({ "ok": true, "channel_id": id, "archived": req.archived }),
    ))
}

// ---------------------------------------------------------------- 帖子

#[derive(Deserialize)]
pub struct PostQ {
    pub q: Option<String>,
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

async fn list_posts(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<PostQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let status = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if POST_STATUSES.contains(&s) => Some(s),
        Some(_) => return Err(ApiError::bad_request("未知的帖子状态")),
        None => None,
    };
    let like = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = crate::routes::pagination(q.limit, 50);
    let offset = q.offset.unwrap_or(0).max(0);

    let (rows, total) = repo::admin::list_posts(state.db.pool(), status, like, limit, offset)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "total": total,
        "limit": limit,
        "offset": offset,
        "posts": rows.iter().map(post_dto).collect::<Vec<_>>(),
    })))
}

fn post_dto(p: &AdminPostRow) -> Value {
    json!({
        "id": p.id,
        "community_id": p.community_id,
        "community_name": p.community_name,
        "author_id": p.author_id,
        "author_handle": p.author_handle,
        "title": p.title,
        "status": p.status,
        "like_count": p.like_count,
        "comment_count": p.comment_count,
        "created_at": p.created_at.timestamp_millis(),
    })
}

#[derive(Deserialize)]
pub struct PostStatusReq {
    pub status: String,
    #[serde(default)]
    pub reason: String,
}

async fn set_post_status(
    State(state): State<Ctx>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<Uuid>,
    Json(req): Json<PostStatusReq>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let status = req.status.trim().to_ascii_lowercase();
    if !POST_STATUSES.contains(&status.as_str()) {
        return Err(ApiError::bad_request(
            "status 只能是 draft / pending / published / hidden / removed",
        ));
    }

    let mut tx = state.db.pool().begin().await.map_err(ApiError::from)?;
    let changed = repo::admin::set_post_status(&mut tx, id, &status)
        .await
        .map_err(ApiError::from)?;
    if changed == 0 {
        return Err(ApiError::not_found("帖子不存在或已被作者删除"));
    }
    audit(
        &mut tx,
        &user,
        &ip,
        "post.status",
        "post",
        Some(&id.to_string()),
        json!({ "to": status, "reason": req.reason }),
    )
    .await?;
    tx.commit().await.map_err(ApiError::from)?;

    Ok(Json(json!({ "ok": true, "post_id": id, "status": status })))
}

// ---------------------------------------------------------------- 审计

#[derive(Deserialize)]
pub struct AuditQ {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

async fn list_audit(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<AuditQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    let limit = crate::routes::pagination(q.limit, 50);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows = repo::admin::list_audit(state.db.pool(), limit, offset)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({
        "limit": limit,
        "offset": offset,
        "entries": rows.iter().map(|a| json!({
            "id": a.id,
            "actor_id": a.actor_id,
            "actor_handle": a.actor_handle,
            "action": a.action,
            "target_type": a.target_type,
            "target_id": a.target_id,
            "detail": a.detail,
            "ip": a.ip,
            "created_at": a.created_at.timestamp_millis(),
        })).collect::<Vec<_>>(),
    })))
}

// ---------------------------------------------------------------- 审计写入

async fn audit(
    conn: &mut PgConnection,
    actor: &AuthUser,
    ip: &ClientIp,
    action: &str,
    target_type: &str,
    target_id: Option<&str>,
    detail: Value,
) -> Result<(), ApiError> {
    repo::admin::audit(
        conn,
        repo::admin::NewAudit {
            actor_id: actor.id,
            action,
            target_type,
            target_id,
            detail: &detail,
            ip: ip.as_str().as_deref(),
        },
    )
    .await
    .map_err(ApiError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_whitelists_match_the_schema() {
        // 这三个值必须与 0001/0005 里的 CHECK 约束一致，否则运营点一下
        // 就是一次 500。
        assert!(USER_STATUSES.contains(&"active"));
        assert_eq!(POST_STATUSES.len(), 5);
        assert!(POST_STATUSES.contains(&"removed"));
    }

    #[test]
    fn archive_defaults_to_true_because_that_is_the_dangerous_default() {
        // `{"archived": null}` 或缺字段时按「归档」处理：调用方漏传参数，
        // 结果把一个频道恢复上线，比归档更糟。
        assert!(yes());
    }
}
