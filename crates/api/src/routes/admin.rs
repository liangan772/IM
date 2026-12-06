//! 运营接口：风控规则发布、判决查询。
//!
//! 鉴权口径是**配置里的 handle 白名单**（`IM_ADMIN_HANDLES`），不是权限位。
//! 理由：权限位是公会内的概念，而规则集是平台级的，两者混用会导致「某个
//! 公会的管理员能改全平台规则」。白名单为空时接口全部返回 403——默认关闭。

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_db::models::RiskRuleRow;
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/admin/risk/reload", post(reload))
        .route("/admin/risk/decisions", get(decisions))
        .route("/admin/risk/rules", get(list_rules).post(upsert_rule))
}

pub(crate) async fn require_admin(state: &Ctx, user_id: Uuid) -> Result<(), ApiError> {
    if state.cfg.admin_handles.is_empty() {
        return Err(ApiError::forbidden("未配置管理员白名单"));
    }
    let u = repo::users::get(state.db.pool(), user_id)
        .await
        .map_err(ApiError::from)?;
    if state
        .cfg
        .admin_handles
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&u.handle))
    {
        Ok(())
    } else {
        Err(ApiError::forbidden("不是管理员"))
    }
}

/// 从库里重新加载规则集并热替换。发布规则后必须调它，否则进程还跑旧快照。
async fn reload(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;
    let v = crate::risk::reload(&state.db, &state.risk)
        .await
        .map_err(ApiError::from)?;
    let snap = state.risk.snapshot();
    Ok(Json(json!({
        "ok": true,
        "ruleset_version": v,
        "rules": snap.len(),
        "warnings": snap.validate(),
    })))
}

#[derive(Deserialize)]
pub struct LimitQ {
    pub limit: Option<i64>,
}

async fn decisions(
    State(state): State<Ctx>,
    user: AuthUser,
    Query(q): Query<LimitQ>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;
    let rows = repo::risk::recent_blocked(state.db.pool(), q.limit.unwrap_or(100))
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "trace_id": d.trace_id,
                "subject_type": d.subject_type,
                "subject_id": d.subject_id,
                "action": d.action,
                "score": d.score,
                "decision": d.decision,
                "hits": d.hits,
                "ruleset_version": d.ruleset_version,
                "created_at": d.created_at.timestamp_millis(),
            })
        })
        .collect();
    Ok(Json(json!({ "decisions": out })))
}

async fn list_rules(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;
    let rows = repo::risk::current_rules(state.db.pool())
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(rule_dto).collect();
    Ok(Json(json!({
        "rules": out,
        "active_version": state.risk.version(),
    })))
}

fn rule_dto(r: &RiskRuleRow) -> Value {
    json!({
        "key": r.key,
        "scope": r.scope,
        "priority": r.priority,
        "when": r.expr,
        "score": r.score,
        "reason": r.reason,
        "hard_deny": r.hard_deny,
        "stop": r.stop,
        "canary_pct": r.canary_pct,
        "requires": r.requires,
    })
}

#[derive(Deserialize)]
pub struct UpsertRuleReq {
    pub key: String,
    pub scope: String,
    pub priority: Option<i32>,
    pub when: Value,
    pub score: i32,
    pub reason: String,
    pub hard_deny: Option<bool>,
    pub stop: Option<bool>,
    pub canary_pct: Option<i32>,
    pub requires: Option<Vec<String>>,
    pub note: Option<String>,
}

/// 写规则。写入后**不自动热更新**——运营需要显式调 `/reload`。
/// 这样「改了规则」和「规则生效」是两个可审计的独立动作。
async fn upsert_rule(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<UpsertRuleReq>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&state, user.id).await?;

    // 先试编译一次：编译不过的规则不允许落库，否则会把整个规则集卡死，
    // 因为 RuleSet::build 是「一条失败整份拒绝」。
    let candidate = im_core::risk::Rule {
        id: req.key.clone(),
        scope: req.scope.clone(),
        priority: req.priority.unwrap_or(100).clamp(0, i32::MAX) as u32,
        when: serde_json::from_value(req.when.clone())
            .map_err(|e| ApiError::bad_request(format!("when 无法解析：{e}")))?,
        then: im_core::risk::Consequence {
            score: req.score,
            reason: req.reason.clone(),
        },
        requires: req.requires.clone().unwrap_or_default(),
        stop: req.stop.unwrap_or(false),
        hard_deny: req.hard_deny.unwrap_or(false),
        canary_pct: req.canary_pct.unwrap_or(0),
        note: req.note.clone().unwrap_or_default(),
    };
    im_core::risk::compile(&candidate)
        .map_err(|e| ApiError::bad_request(format!("规则编译失败：{e}")))?;

    let version = repo::risk::upsert_rule(
        state.db.pool(),
        repo::risk::UpsertRule {
            scope: &req.scope,
            key: &req.key,
            priority: candidate.priority as i32,
            expr: req.when,
            score: req.score,
            reason: &req.reason,
            hard_deny: candidate.hard_deny,
            stop: candidate.stop,
            canary_pct: candidate.canary_pct,
            requires: &candidate.requires,
            note: &candidate.note,
            updated_by: Some(user.id),
        },
    )
    .await
    .map_err(ApiError::from)?;

    Ok(Json(json!({
        "ok": true,
        "key": req.key,
        "version": version,
        "note": "已落库但未生效，请调用 POST /v1/admin/risk/reload",
    })))
}
