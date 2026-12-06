//! 消息上行与历史拉取。
//!
//! 这是一条链路上唯一会「既写库又跑风控」的地方，所以每个步骤的顺序都是
//! 有理由的，不要随手重排：
//!
//! ```text
//! 1. 权限（SEND_MESSAGE）        —— 最便宜的检查放最前
//! 2. 限流计数（Redis）           —— 计数先加，风控才能看到这一次
//! 3. 组装事实 + 裁决             —— 纯内存，无 IO
//! 4. Deny → 直接返回             —— 不落库，但判决要留痕
//! 5. 幂等键检查                  —— 重试不该重复扣限流之外的任何东西
//! 6. 单事务：取 seq + 写消息 + 写 outbox + 写判决
//! 7. 回填幂等键                  —— 让下一次重试拿到同一份响应
//! ```
//!
//! 第 7 步放在事务提交之后：如果提交失败，幂等键就不该被写，否则下一次
//! 重试会拿到一条根本没落库的消息。

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, patch};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_cache::keys;
use im_core::perm::Permissions;
use im_core::risk::{Decision, Facts, Outcome};
use im_db::models::MessageRow;
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::ip::{ClientIp, DeviceId};
use crate::risk::{FactBuilder, Rates};
use crate::routes::{pagination, require_perm};
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route(
            "/channels/{id}/messages",
            get(list_messages).post(send_message),
        )
        // 静态段优先于参数段：`search` 不会被 `{seq}` 抢走。
        .route("/channels/{id}/messages/search", get(search_messages))
        // 用 seq 定位而不是内部 id：seq 是客户端手上唯一稳定且连续的
        // 位置信息，让客户端为编辑再去记一个 id 只是多一份要同步的状态。
        .route(
            "/channels/{id}/messages/{seq}",
            patch(edit_message).delete(delete_message),
        )
}

pub fn message_dto(m: &MessageRow) -> Value {
    json!({
        "id": m.id,
        "channel_id": m.channel_id,
        "seq": m.seq,
        "sender_id": m.sender_id,
        "kind": m.kind,
        "content": m.content,
        "reply_to": m.reply_to,
        "created_at": m.created_at.timestamp_millis(),
        "edited_at": m.edited_at.map(|t| t.timestamp_millis()),
        "deleted_at": m.deleted_at.map(|t| t.timestamp_millis()),
    })
}

#[derive(Deserialize)]
pub struct SendReq {
    /// 客户端生成的消息 ID，用于幂等。也可以用 `Idempotency-Key` 头传。
    pub client_msg_id: Option<Uuid>,
    pub content: Value,
    pub reply_to: Option<i64>,
    pub kind: Option<String>,
    pub mentions: Option<Vec<Uuid>>,
}

/// 单来源 IP 每分钟允许的消息条数。
///
/// 这是**硬拒绝**，不经过风控打分。风控回答的是「这条内容该不该发」，
/// 而这里的回答是「这个来源已经明显是在灌流量了，连评分都不值得跑」。
/// 阈值给得比正常用户宽得多：一个办公室共享出口、一个校园网 NAT，
/// 一分钟几十条很正常。
const MSG_MAX_PER_IP: u64 = 200;

/// 单设备（同一用户、同一 `X-Device-Id`）每分钟消息条数。
///
/// 比 IP 维度严，因为它没有「多人共享」的问题。设备 ID 客户端可伪造，
/// 所以它只是个公平性约束，不承担安全职责——真正的兜底是用户维度与
/// IP 维度。
const MSG_MAX_PER_DEVICE: u64 = 60;

async fn send_message(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(channel_id): Path<Uuid>,
    ip: ClientIp,
    device: DeviceId,
    headers: HeaderMap,
    Json(req): Json<SendReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, channel_id, Permissions::SEND_MESSAGE).await?;

    let kind = req.kind.as_deref().unwrap_or("text");
    if !["text", "image", "file", "system"].contains(&kind) {
        return Err(ApiError::bad_request("未知的消息类型"));
    }

    // 内容体积：先序列化再量，比信任客户端的 Content-Length 可靠
    let content_str = serde_json::to_string(&req.content)
        .map_err(|e| ApiError::bad_request(format!("content 不合法：{e}")))?;
    if content_str.len() > 8 * 1024 {
        return Err(ApiError::bad_request("消息内容超过 8KB"));
    }

    // IP / 设备维度：先于风控，直接拒绝。
    // 拿不到 IP 或设备 ID 就跳过，不猜——见 `ip.rs` 的说明。
    if let Some(ip) = ip.as_str() {
        let n = state
            .cache
            .incr(
                &keys::rate("msg_ip", &ip, "1m"),
                Some(std::time::Duration::from_secs(60)),
            )
            .await
            .ok();
        if n.is_some_and(|n| n > MSG_MAX_PER_IP) {
            tracing::warn!(%ip, user = %user.id, "同来源发消息过快，已拒绝");
            return Err(ApiError::too_many("来源地址发送过于频繁，请稍后再试"));
        }
    }
    if let Some(dev) = &device.0 {
        let subject = format!("{}:{}", user.id, dev);
        let n = state
            .cache
            .incr(
                &keys::rate("msg_dev", &subject, "1m"),
                Some(std::time::Duration::from_secs(60)),
            )
            .await
            .ok();
        if n.is_some_and(|n| n > MSG_MAX_PER_DEVICE) {
            return Err(ApiError::too_many("该设备发送过于频繁，请稍后再试"));
        }
    }

    // 限流计数。先加后判：让风控看到「含这一次」的计数。
    // Redis 故障时不阻断业务——返回 None，规则自己整条跳过。
    let msg_1m = state
        .cache
        .incr(
            &keys::rate("msg", &user.id.to_string(), "1m"),
            Some(std::time::Duration::from_secs(60)),
        )
        .await
        .ok();
    let msg_10s = state
        .cache
        .incr(
            &keys::rate("msg", &user.id.to_string(), "10s"),
            Some(std::time::Duration::from_secs(10)),
        )
        .await
        .ok();

    // 组装事实
    let db_user = repo::users::get(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    let now = Utc::now();
    let text = req
        .content
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut fb = FactBuilder::new("message.create");
    fb.account(db_user.created_at, now)
        .content(text)
        .rates(&Rates {
            msg_1m: msg_1m.map(|v| v as i64),
            msg_10s: msg_10s.map(|v| v as i64),
            ..Default::default()
        });
    let facts = fb.build();

    let trace_id = Uuid::now_v7();
    let outcome = state.risk.evaluate(&facts, &user.id.to_string());

    if outcome.decision == Decision::Deny {
        return Err(deny(
            &state,
            trace_id,
            user.id,
            "message.create",
            &facts,
            &outcome,
        )
        .await);
    }

    // 幂等键：优先用头，其次用 body 里的 client_msg_id
    let client_msg_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| Uuid::parse_str(s).ok())
        .or(req.client_msg_id)
        .unwrap_or_else(Uuid::now_v7);

    let idem_key = keys::idem("msg", &format!("{channel_id}:{client_msg_id}"));

    if let Ok(Some(cached)) = state.cache.get(&idem_key).await {
        if let Ok(v) = serde_json::from_str::<Value>(&cached) {
            return Ok(Json(v));
        }
    }

    let mentions = req.mentions.unwrap_or_default();
    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let appended = match repo::messages::append(
        &mut tx,
        repo::messages::NewMessage {
            channel_id,
            sender_id: user.id,
            kind,
            content: req.content.clone(),
            reply_to: req.reply_to,
            client_msg_id,
            mentions: &mentions,
        },
    )
    .await
    {
        Ok(a) => a,
        Err(im_shared::Error::Conflict(_)) => {
            // 并发重试：另一条请求已经写进去了，回滚并返回已有的那条
            drop(tx);
            let existing = repo::messages::by_client_id(state.db.pool(), channel_id, client_msg_id)
                .await
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::conflict("消息写入冲突，请重试"))?;
            return Ok(Json(message_dto(&existing)));
        }
        Err(e) => return Err(ApiError::from(e)),
    };

    repo::messages::record_decision(
        &mut tx,
        repo::messages::DecisionRecord {
            trace_id,
            subject_type: "user",
            subject_id: Some(user.id),
            action: "message.create",
            facts: &json!(facts.raw()),
            hits: &im_core::risk::hits_to_json(&outcome.hits),
            score: outcome.score,
            decision: outcome.decision.as_str(),
            ruleset_version: state.risk.version(),
            latency_us: 0,
        },
    )
    .await
    .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let dto = json!({
        "id": appended.id,
        "channel_id": channel_id,
        "seq": appended.seq,
        "sender_id": user.id,
        "kind": kind,
        "content": req.content,
        "reply_to": req.reply_to,
        "created_at": appended.created_at.timestamp_millis(),
        "client_msg_id": client_msg_id,
    });

    // 幂等窗口 5 分钟。太长会白占内存，太短覆盖不住客户端重试窗口。
    let _ = state
        .cache
        .set(
            &idem_key,
            &dto.to_string(),
            Some(std::time::Duration::from_secs(300)),
        )
        .await;

    Ok(Json(dto))
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

async fn list_messages(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(channel_id): Path<Uuid>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, channel_id, Permissions::VIEW_CHANNEL).await?;
    let limit = pagination(q.limit, 50);

    let rows = match (q.after, q.before) {
        (Some(a), _) => repo::messages::list_after(state.db.pool(), channel_id, a, limit).await,
        (None, Some(b)) => repo::messages::list_before(state.db.pool(), channel_id, b, limit).await,
        (None, None) => {
            // 没给游标：给最新的一屏。head+1 作为上界，避免多一次查询。
            let head = repo::channels::head_seq(state.db.pool(), channel_id)
                .await
                .map_err(ApiError::from)?;
            repo::messages::list_before(state.db.pool(), channel_id, head + 1, limit).await
        }
    }
    .map_err(ApiError::from)?;

    let msgs: Vec<Value> = rows.iter().map(message_dto).collect();
    Ok(Json(json!({
        "messages": msgs,
        "has_more": msgs.len() as i64 == limit,
    })))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// 频道内检索消息。
///
/// 只看 `content.text`，不搜附件名和表情名——那些字段的结构还没定，
/// 一旦定了就是另一条 SQL，而不是把现有的这条变得越来越像全文索引。
///
/// 权限是 `VIEW_CHANNEL`：搜索是读操作，能看这个频道才能搜它。
/// 不额外要求 `MANAGE_MESSAGES`——否则普通成员没法找自己上周说过的话，
/// 而「能看全部历史」和「能搜全部历史」本来就是同一个权限。
async fn search_messages(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(channel_id): Path<Uuid>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, channel_id, Permissions::VIEW_CHANNEL).await?;

    let term = q.q.trim();
    if term.is_empty() {
        return Err(ApiError::bad_request("搜索词不能为空"));
    }
    if term.chars().count() > 64 {
        return Err(ApiError::bad_request("搜索词过长"));
    }

    let rows = repo::messages::search(state.db.pool(), channel_id, term, q.limit.unwrap_or(20))
        .await
        .map_err(ApiError::from)?;
    let msgs: Vec<Value> = rows.iter().map(message_dto).collect();
    Ok(Json(json!({ "messages": msgs, "query": term })))
}

/// 拦截也留痕：不写这条，事后就没法回答「这个人当时为什么被拦」。
///
/// 抽成函数而不是复制两份，是因为「编辑」路径也必须走同一套留痕——
/// 如果编辑不复核风控，发一条无害内容再改成本来的违规内容就能绕过。
async fn deny(
    state: &Ctx,
    trace_id: Uuid,
    user_id: Uuid,
    action: &str,
    facts: &Facts,
    outcome: &Outcome,
) -> ApiError {
    let recorded: Result<(), ApiError> = async {
        let mut tx = state
            .db
            .pool()
            .begin()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
        repo::messages::record_decision(
            &mut tx,
            repo::messages::DecisionRecord {
                trace_id,
                subject_type: "user",
                subject_id: Some(user_id),
                action,
                facts: &json!(facts.raw()),
                hits: &im_core::risk::hits_to_json(&outcome.hits),
                score: outcome.score,
                decision: outcome.decision.as_str(),
                ruleset_version: state.risk.version(),
                latency_us: 0,
            },
        )
        .await
        .map_err(ApiError::from)?;
        tx.commit()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
        Ok(())
    }
    .await;

    // 留痕失败不该把「本来就被拒」变成 500：用户看到的结果是一样的，
    // 而 500 会让客户端以为可以重试。
    if let Err(e) = recorded {
        tracing::error!(error = %e.status(), action, "风控判决写入失败");
    }

    ApiError::new(
        axum::http::StatusCode::FORBIDDEN,
        "risk_denied",
        "内容被风控拦截",
        format!(
            "命中规则：{}",
            outcome
                .hits
                .iter()
                .filter(|h| !h.shadow)
                .map(|h| h.reason.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
}

#[derive(Deserialize)]
pub struct EditReq {
    pub content: Value,
}

/// 编辑。校验顺序：权限 → 体积 → 归属 → 风控 → 写库。
///
/// 风控放在写库前而不是写库后：写完再拦就只能回滚，而回滚之后
/// 客户端可能已经收到了广播事件（outbox 已入队），造成「推了又说没有」。
async fn edit_message(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((channel_id, seq)): Path<(Uuid, i64)>,
    Json(req): Json<EditReq>,
) -> Result<Json<Value>, ApiError> {
    require_perm(&state, user.id, channel_id, Permissions::SEND_MESSAGE).await?;

    let content_str = serde_json::to_string(&req.content)
        .map_err(|e| ApiError::bad_request(format!("content 不合法：{e}")))?;
    if content_str.len() > 8 * 1024 {
        return Err(ApiError::bad_request("消息内容超过 8KB"));
    }

    let existing = repo::messages::by_seq(state.db.pool(), channel_id, seq)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("消息不存在"))?;

    if existing.sender_id != Some(user.id) {
        return Err(ApiError::forbidden("只能编辑自己发的消息"));
    }
    if existing.deleted_at.is_some() {
        return Err(ApiError::conflict("消息已删除，无法编辑"));
    }
    if existing.kind != "text" {
        return Err(ApiError::bad_request("该类型消息不支持编辑"));
    }

    let db_user = repo::users::get(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    let now = Utc::now();
    let text = req
        .content
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut fb = FactBuilder::new("message.edit");
    fb.account(db_user.created_at, now).content(text);
    let facts = fb.build();

    let trace_id = Uuid::now_v7();
    let outcome = state.risk.evaluate(&facts, &user.id.to_string());
    if outcome.decision == Decision::Deny {
        return Err(deny(&state, trace_id, user.id, "message.edit", &facts, &outcome).await);
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    repo::messages::edit(&mut tx, channel_id, seq, user.id, &req.content)
        .await
        .map_err(ApiError::from)?;

    repo::messages::record_decision(
        &mut tx,
        repo::messages::DecisionRecord {
            trace_id,
            subject_type: "user",
            subject_id: Some(user.id),
            action: "message.edit",
            facts: &json!(facts.raw()),
            hits: &im_core::risk::hits_to_json(&outcome.hits),
            score: outcome.score,
            decision: outcome.decision.as_str(),
            ruleset_version: state.risk.version(),
            latency_us: 0,
        },
    )
    .await
    .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({
        "id": existing.id,
        "channel_id": channel_id,
        "seq": seq,
        "content": req.content,
        "edited_at": now.timestamp_millis(),
    })))
}

/// 撤回。作者本人可以删自己的；其他人需要 MANAGE_MESSAGES。
async fn delete_message(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((channel_id, seq)): Path<(Uuid, i64)>,
) -> Result<Json<Value>, ApiError> {
    // 只解析一次权限：这条路径既要判「能不能看」，又要判「能不能管别人」，
    // 分两次调用等于把同一组查询跑两遍。
    let perms = crate::routes::channel_permissions(&state, user.id, channel_id).await?;
    if !perms.contains(Permissions::VIEW_CHANNEL) {
        return Err(ApiError::forbidden("无权查看该频道"));
    }

    let existing = repo::messages::by_seq(state.db.pool(), channel_id, seq)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("消息不存在"))?;

    if existing.sender_id != Some(user.id) && !perms.contains(Permissions::MANAGE_MESSAGES) {
        return Err(ApiError::forbidden("只能删除自己的消息"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    repo::messages::soft_delete(&mut tx, channel_id, seq)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(
        json!({ "ok": true, "channel_id": channel_id, "seq": seq }),
    ))
}
