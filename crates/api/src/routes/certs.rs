//! 证书 REST。
//!
//! 三条路径的鉴权口径完全不同，不能混：
//! * 签发 —— 需要公会内 `ISSUE_CERTIFICATE` 权限 **且** 通过 gate（平台级资格）；
//! * 列表 —— 公会成员可见；
//! * 验真 —— **匿名**可访问。验真接口必须能被外部系统直接调，否则「防伪」
//!   就退化成了「内部才查得到」。

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_core::gate::{self, CertKind, CertState, Gate};
use im_core::perm::Permissions;
use im_db::models::CertificateRow;
use im_db::repo;

use crate::auth::{AuthUser, MaybeAuth};
use crate::error::ApiError;
use crate::routes::require_guild_perm;
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route(
            "/guilds/{id}/certificates",
            get(list_guild_certs).post(issue_cert),
        )
        .route("/guilds/{id}/certificates/{code}/revoke", post(revoke_cert))
        .route("/me/certificates", get(list_my_certs))
        .route("/certificates/{code}", get(get_cert))
        .route("/certificates/{code}/verify", get(verify_cert))
}

fn cert_dto(c: &CertificateRow) -> Value {
    json!({
        "id": c.id,
        "code": c.code,
        "kind": c.kind,
        "guild_id": c.guild_id,
        "holder_user_id": c.holder_user_id,
        "status": c.status,
        "snapshot": c.snapshot,
        "issued_at": c.issued_at.timestamp_millis(),
        "expires_at": c.expires_at.map(|t| t.timestamp_millis()),
        "revoked_at": c.revoked_at.map(|t| t.timestamp_millis()),
        "key_id": c.key_id,
        "payload_sha256": c.payload_sha256,
    })
}

#[derive(Deserialize)]
pub struct IssueReq {
    pub kind: String,
    pub holder_user_id: Uuid,
    pub title: String,
    pub expires_in_days: Option<i64>,
}

async fn issue_cert(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(guild_id): Path<Uuid>,
    Json(req): Json<IssueReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, guild_id, Permissions::ISSUE_CERTIFICATE).await?;

    let kind = CertKind::parse(&req.kind).ok_or_else(|| ApiError::bad_request("未知的证书类型"))?;

    if req.title.trim().is_empty() || req.title.chars().count() > 96 {
        return Err(ApiError::bad_request("证书标题须为 1–96 字符"));
    }

    let guild = repo::guilds::get(state.db.pool(), guild_id)
        .await
        .map_err(ApiError::from)?;
    let holder = repo::guilds::member_of(state.db.pool(), guild_id, req.holder_user_id)
        .await
        .map_err(ApiError::from)?;

    // 章程（charter）只能由会长签发，且一个公会只有一张；其余证书要求
    // 持有人在公会内。
    if kind == CertKind::Charter {
        if guild.owner_id != user.id {
            return Err(ApiError::forbidden("只有会长可以签发章程"));
        }
    } else if holder.is_none() {
        return Err(ApiError::bad_request("被签发人不是公会成员"));
    }

    // gate：签发职务证书本身需要「有职务」。会长天然满足，避免会长被自己
    // 的第一张证书卡住。
    if kind != CertKind::Charter && guild.owner_id != user.id {
        let rows = repo::certs::active_kinds(state.db.pool(), guild_id, user.id)
            .await
            .map_err(ApiError::from)?;
        let held: Vec<CertState> = rows
            .iter()
            .filter_map(|r| {
                CertKind::parse(&r.kind).map(|k| CertState {
                    kind: k,
                    active: r.active,
                    valid_until: r.valid_until,
                })
            })
            .collect();
        if !gate::can(&held, Gate::DeclareMatch, Utc::now()) {
            return Err(ApiError::forbidden("签发人本身未持有有效职务证书"));
        }
    }

    // 编号：用独立序列，避免同一毫秒内重复
    let seq: i64 = sqlx::query_scalar("SELECT nextval('certificate_code_seq')")
        .fetch_one(state.db.pool())
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    let yymm = Utc::now().format("%y%m").to_string();
    let code = im_core::certcode::make_code(kind.as_str(), &yymm, seq as u64);

    let issued_at = Utc::now();
    let expires_at = req
        .expires_in_days
        .map(|d| issued_at + Duration::days(d.clamp(1, 3650)));

    // 快照自包含：验真时不需要回查任何业务表。
    let snapshot = json!({
        "schema": "cert/v1",
        "code": code,
        "kind": kind.as_str(),
        "guild_id": guild_id,
        "guild_slug": guild.slug,
        "guild_name": guild.name,
        "holder_user_id": req.holder_user_id,
        "title": req.title.trim(),
        "issued_at": issued_at.timestamp_millis(),
        "expires_at": expires_at.map(|t| t.timestamp_millis()),
        "issuer_user_id": user.id,
    });

    let (signature, digest) = state.cert.sign(&snapshot).map_err(ApiError::from)?;

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let row = repo::certs::issue(
        &mut tx,
        repo::certs::NewCert {
            id: Uuid::now_v7(),
            code: &code,
            kind: kind.as_str(),
            template_id: None,
            guild_id,
            holder_user_id: req.holder_user_id,
            snapshot,
            expires_at,
            signature: &signature,
            key_id: state.cert.key_id(),
            payload_sha256: &digest,
        },
    )
    .await
    .map_err(crate::error::from_db)?;

    repo::guilds::audit(
        &mut tx,
        guild_id,
        Some(user.id),
        "certificate.issue",
        Some("certificate"),
        Some(&code),
        None,
    )
    .await
    .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(cert_dto(&row)))
}

async fn list_guild_certs(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(guild_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let guild = repo::guilds::get(state.db.pool(), guild_id)
        .await
        .map_err(ApiError::from)?;
    let member = repo::guilds::member_of(state.db.pool(), guild_id, user.id)
        .await
        .map_err(ApiError::from)?;
    if member.is_none() && guild.owner_id != user.id {
        return Err(ApiError::forbidden("不是公会成员"));
    }

    let rows = repo::certs::list_for_guild(state.db.pool(), guild_id)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(cert_dto).collect();
    Ok(Json(json!({ "certificates": out })))
}

async fn list_my_certs(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let rows = repo::certs::list_for_holder(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(cert_dto).collect();
    Ok(Json(json!({ "certificates": out })))
}

async fn get_cert(
    State(state): State<Ctx>,
    _who: MaybeAuth,
    Path(code): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !im_core::certcode::verify_code(&code) {
        return Err(ApiError::not_found("编号格式不合法"));
    }
    let row = repo::certs::by_code(state.db.pool(), &code)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("证书不存在"))?;
    Ok(Json(cert_dto(&row)))
}

/// 验真。返回 `valid` 而不只是 200/404——调用方需要区分「编号不存在」
/// 「已吊销」「已过期」三种情况。
async fn verify_cert(
    State(state): State<Ctx>,
    _who: MaybeAuth,
    Path(code): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string());
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let ua_ref = ua.as_deref();

    if !im_core::certcode::verify_code(&code) {
        let _ =
            repo::certs::log_verify(state.db.pool(), &code, ip.as_deref(), ua_ref, "bad_format")
                .await;
        return Ok(Json(json!({ "valid": false, "reason": "bad_format" })));
    }

    let Some(row) = repo::certs::by_code(state.db.pool(), &code)
        .await
        .map_err(ApiError::from)?
    else {
        let _ = repo::certs::log_verify(state.db.pool(), &code, ip.as_deref(), ua_ref, "not_found")
            .await;
        return Ok(Json(json!({ "valid": false, "reason": "not_found" })));
    };

    // 签名自校验：库里存的那份快照是否真的由本项目私钥签出。
    // 这一步防的是「有人直接改库把 snapshot 换掉」。
    let sig_ok = crate::cert::verify(
        &row.snapshot,
        &row.payload_sha256,
        &row.signature,
        &state.cert.public_key_b64(),
    );

    let now = Utc::now();
    let expired = row.expires_at.is_some_and(|t| now >= t);
    let valid = row.status == "issued" && !expired && sig_ok;

    let reason = if !sig_ok {
        "signature_mismatch"
    } else if row.status != "issued" {
        row.status.as_str()
    } else if expired {
        "expired"
    } else {
        "ok"
    };

    let _ = repo::certs::log_verify(state.db.pool(), &code, ip.as_deref(), ua_ref, reason).await;

    Ok(Json(json!({
        "valid": valid,
        "reason": reason,
        "certificate": {
            "code": row.code,
            "kind": row.kind,
            "guild_id": row.guild_id,
            "holder_user_id": row.holder_user_id,
            "status": row.status,
            "issued_at": row.issued_at.timestamp_millis(),
            "expires_at": row.expires_at.map(|t| t.timestamp_millis()),
        },
    })))
}

#[derive(Deserialize, Default)]
pub struct RevokeReq {
    pub reason: Option<String>,
}

/// 吊销。与签发同权限：能发就得能收，否则发错一张证之后没人能补救。
///
/// 只校验证书属于本公会，不校验持有人——吊销是公会对自己发出的证书
/// 行使管辖权，与持有人当前意愿无关。
async fn revoke_cert(
    State(state): State<Ctx>,
    user: AuthUser,
    Path((guild_id, code)): Path<(Uuid, String)>,
    Json(req): Json<RevokeReq>,
) -> Result<Json<Value>, ApiError> {
    require_guild_perm(&state, user.id, guild_id, Permissions::ISSUE_CERTIFICATE).await?;

    let cert = repo::certs::by_code(state.db.pool(), &code)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("证书不存在"))?;

    if cert.guild_id != Some(guild_id) {
        // 跨公会吊销一律当作不存在：泄露「这张证属于别的公会」没有意义，
        // 但会让攻击者能拿任意 code 探测哪些是有效证书。
        return Err(ApiError::not_found("证书不存在"));
    }

    let reason = req
        .reason
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("未说明原因");
    if reason.chars().count() > 200 {
        return Err(ApiError::bad_request("吊销原因不得超过 200 字"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    repo::certs::revoke(&mut tx, cert.id, user.id, reason)
        .await
        .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    tracing::info!(
        code = %cert.code,
        guild = %guild_id,
        actor = %user.id,
        reason,
        "证书已吊销"
    );

    Ok(Json(json!({
        "ok": true,
        "code": cert.code,
        "status": "revoked",
        "reason": reason,
    })))
}
