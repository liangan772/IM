//! 注册 / 登录 / 刷新 / 登出。
//!
//! # refresh 轮换
//!
//! 每次刷新都吊销旧会话、发一个新会话。这样被盗的 refresh 只能用一次，
//! 且一旦真用户也来刷新就会失败——这是一次可观测的异常信号。
//! 代价是并发刷新（多标签页同时刷）会有一个失败，前端要能容忍并重试。

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use im_db::models::UserRow;
use im_db::repo;
use im_shared::crypto;

use crate::auth::{self, AuthUser};
use crate::error::ApiError;
use crate::ip::ClientIp;
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/auth/register", post(register))
        .route("/auth/login", post(login))
        .route("/auth/refresh", post(refresh))
        .route("/auth/logout", post(logout))
        .route("/auth/me", get(me).patch(update_me))
        .route("/auth/me/handle", axum::routing::put(update_handle))
        // 同一份资料的两个别名：`/v1/me` 更符合「我是当前主体」的语义，
        // `/v1/auth/me` 保持了已有客户端的路径。两条路由指向同一个 handler。
        .route("/me", get(me).patch(update_me))
}

#[derive(Deserialize)]
pub struct RegisterReq {
    pub handle: String,
    pub email: String,
    pub password: String,
    pub display_name: Option<String>,
}

#[derive(Deserialize)]
pub struct LoginReq {
    /// handle 或 email 都行。按含 `@` 判断走哪个查询。
    pub account: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct RefreshReq {
    pub refresh_token: String,
}

#[derive(Serialize)]
pub struct TokenPair {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
}

pub fn user_dto(u: &UserRow) -> Value {
    json!({
        "id": u.id,
        "handle": u.handle,
        "email": u.email,
        "display_name": u.display_name,
        "avatar_key": u.avatar_key,
        "created_at": u.created_at.timestamp_millis(),
    })
}

/// 签发一对令牌并落会话。抽出来是因为登录和刷新都要用。
async fn issue_session(
    state: &Ctx,
    user: &UserRow,
    ua: Option<String>,
    ip: Option<String>,
) -> Result<TokenPair, ApiError> {
    let sid = Uuid::now_v7();
    let (access, expires_at) =
        auth::issue_access(&state.cfg, user.id, sid).map_err(ApiError::from)?;
    let (refresh_token, refresh_hash) = auth::new_refresh();
    let exp = Utc::now() + Duration::seconds(state.cfg.refresh_ttl_secs);

    repo::users::create_session(
        state.db.pool(),
        sid,
        user.id,
        &refresh_hash,
        ua.as_deref(),
        ip.as_deref(),
        exp,
    )
    .await
    .map_err(ApiError::from)?;

    Ok(TokenPair {
        access_token: access,
        refresh_token,
        expires_at,
    })
}

async fn register(
    State(state): State<Ctx>,
    Json(req): Json<RegisterReq>,
) -> Result<Json<Value>, ApiError> {
    // handle 一律小写入库。库里唯一索引本来就建在 `lower(handle)` 上，
    // 但保留原样写入会留下「Admin」与「admin」看着不同、实际同一身份的历史
    // 数据；更麻烦的是管理员白名单用的是大小写不敏感比较，一旦哪天索引被
    // 改回精确匹配，就等于送出提权路径。源头统一最省事。
    let handle = req.handle.trim().to_lowercase();
    auth::check_handle(&handle).map_err(ApiError::bad_request)?;
    auth::check_password_strength(&req.password).map_err(ApiError::bad_request)?;
    if !req.email.contains('@') || req.email.len() > 254 {
        return Err(ApiError::bad_request("邮箱格式不合法"));
    }

    let hash = auth::hash_password(req.password)
        .await
        .map_err(ApiError::from)?;

    let user = repo::users::create(
        state.db.pool(),
        repo::users::NewUser {
            id: Uuid::now_v7(),
            handle: &handle,
            email: req.email.trim().to_lowercase().as_str(),
            password_hash: &hash,
            display_name: req.display_name.as_deref().unwrap_or(&handle),
        },
    )
    .await
    .map_err(crate::error::from_db)?;

    // 注册即登录。少一次往返，也少一次密码在前端停留的时间。
    let tokens = issue_session(&state, &user, None, None).await?;

    Ok(Json(json!({
        "user": user_dto(&user),
        "token": tokens,
    })))
}

/// 同一账号 10 分钟内允许的失败次数上限。
const LOGIN_MAX_FAILS: u64 = 10;

/// 同一来源 IP 10 分钟内允许的登录**尝试**次数。
///
/// 比账号维度宽得多：一个公司出口、一个运营商 NAT 后面可能坐着几百人，
/// 阈值定得太紧会把正常用户一起锁死。这里挡的不是「猜某个账号的口令」
/// （那是账号维度的事），而是「拿一个 IP 批量试成千上万个账号」——
/// 这种扫描每个账号只试一两次，账号维度根本看不见。
///
/// 只在配置了 `IM_TRUSTED_PROXIES` 或能拿到真实对端地址时才生效；
/// 判定不出来（`ClientIp` 为 `None`）就跳过，不做任何猜测。
const LOGIN_MAX_PER_IP: u64 = 100;

async fn login(
    State(state): State<Ctx>,
    ip: ClientIp,
    Json(req): Json<LoginReq>,
) -> Result<Json<Value>, ApiError> {
    let account = req.account.trim().to_lowercase();

    // IP 维度先判：它比账号维度便宜（一次 INCR），而且能挡住「每个账号
    // 只错一次」的撞库扫描。拿不到 IP 时整段跳过。
    if let Some(ip) = ip.as_str() {
        let n = state
            .cache
            .incr(
                &im_cache::keys::rate("login_ip", &ip, "10m"),
                Some(std::time::Duration::from_secs(600)),
            )
            .await
            .ok();
        if n.is_some_and(|n| n > LOGIN_MAX_PER_IP) {
            tracing::warn!(%ip, "同一来源登录尝试过多，已拒绝");
            return Err(ApiError::too_many("来源地址登录尝试过于频繁，请稍后再试"));
        }
    }

    // 计数放在校验之前：先加后判，这一次本身也要算进去。
    // Redis 故障时返回 None，此时放行——锁死所有人比多几次尝试更糟。
    let attempts = state
        .cache
        .incr(
            &im_cache::keys::rate("login", &account, "10m"),
            Some(std::time::Duration::from_secs(600)),
        )
        .await
        .ok();
    if attempts.is_some_and(|n| n > LOGIN_MAX_FAILS) {
        return Err(ApiError::too_many("登录尝试过于频繁，请 10 分钟后再试"));
    }

    let found = if account.contains('@') {
        repo::users::by_email(state.db.pool(), &account).await
    } else {
        repo::users::by_handle(state.db.pool(), &account).await
    }
    .map_err(ApiError::from)?;

    // 账号不存在时也跑一次哈希校验，避免通过响应耗时区分「账号不存在」
    // 与「口令错误」——那等于送了一个账号枚举接口。
    let (user, ok) = match found {
        Some(u) => {
            let ok = auth::verify_password(req.password.clone(), u.password_hash.clone())
                .await
                .map_err(ApiError::from)?;
            (Some(u), ok)
        }
        None => {
            let _ = auth::verify_password(req.password.clone(), dummy_hash().await)
                .await
                .map_err(ApiError::from)?;
            (None, false)
        }
    };

    let Some(user) = user.filter(|_| ok) else {
        return Err(ApiError::unauthorized("账号或口令错误"));
    };

    if user.status != "active" {
        return Err(ApiError::forbidden("账号已被封禁或注销"));
    }

    let tokens = issue_session(&state, &user, None, None).await?;

    // 成功一次就把失败计数清掉：否则一个正常用户每天登录几次，
    // 十天下来也会撞上限，变成「越活跃越容易被锁」。
    //
    // IP 那个计数**不清零**：它是「这个来源在 10 分钟里试了多少次」的总量，
    // 一个人登录成功不代表同 IP 的其他尝试是干净的。
    let _ = state
        .cache
        .del(&im_cache::keys::rate("login", &account, "10m"))
        .await;

    Ok(Json(json!({
        "user": user_dto(&user),
        "token": tokens,
    })))
}

/// 刷新。旧 refresh 一次性：用完立即吊销。
async fn refresh(
    State(state): State<Ctx>,
    Json(req): Json<RefreshReq>,
) -> Result<Json<Value>, ApiError> {
    let hash = crypto::sha256_hex(req.refresh_token.as_bytes());
    let session = repo::users::session_by_hash(state.db.pool(), &hash)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unauthorized("refresh 无效"))?;

    if !repo::users::session_is_valid(&session, Utc::now()) {
        return Err(ApiError::unauthorized("refresh 已过期或被吊销"));
    }

    let user = repo::users::get(state.db.pool(), session.user_id)
        .await
        .map_err(ApiError::from)?;
    if user.status != "active" {
        return Err(ApiError::forbidden("账号已被封禁"));
    }

    repo::users::revoke_session(state.db.pool(), session.id)
        .await
        .map_err(ApiError::from)?;

    let tokens = issue_session(&state, &user, None, None).await?;
    Ok(Json(json!({ "token": tokens })))
}

async fn logout(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    repo::users::revoke_session(state.db.pool(), user.session_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "ok": true })))
}

async fn me(State(state): State<Ctx>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let u = repo::users::get(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(user_dto(&u)))
}

#[derive(Deserialize)]
pub struct UpdateMeReq {
    pub display_name: Option<String>,
    /// 空串表示清除头像。
    pub avatar_key: Option<String>,
}

async fn update_me(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<UpdateMeReq>,
) -> Result<Json<Value>, ApiError> {
    if req.display_name.is_none() && req.avatar_key.is_none() {
        return Err(ApiError::bad_request("没有需要更新的字段"));
    }

    let display_name = match req.display_name.as_deref() {
        None => None,
        Some(n) => {
            let n = n.trim();
            let len = n.chars().count();
            if len == 0 || len > 64 {
                return Err(ApiError::bad_request("昵称须为 1–64 字符"));
            }
            Some(n)
        }
    };

    // 只校验形状，不校验真实性：`avatar_key` 是对象存储里的键，本服务不
    // 负责它的生命周期（上传走预签名，删除由存储侧清理）。这里能挡住的
    // 是「塞一段超长字符串把列撑爆」和「塞路径穿越串」两类误用。
    let avatar_key = match req.avatar_key.as_deref() {
        None => None,
        Some(k) => {
            if k.len() > 256 {
                return Err(ApiError::bad_request("头像键过长"));
            }
            if k.contains("..") || k.contains('\\') {
                return Err(ApiError::bad_request("头像键含非法字符"));
            }
            Some(k)
        }
    };

    let u = repo::users::update_profile(state.db.pool(), user.id, display_name, avatar_key)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(user_dto(&u)))
}

#[derive(Deserialize)]
pub struct UpdateHandleReq {
    pub handle: String,
}

/// 改账号名。
///
/// refresh 不动：改 handle 不影响任何已签发的令牌（令牌里带的是 user id
/// 和 session id）。这也意味着**不需要**重新登录。
async fn update_handle(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<UpdateHandleReq>,
) -> Result<Json<Value>, ApiError> {
    let handle = req.handle.trim().to_lowercase();
    auth::check_handle(&handle).map_err(ApiError::bad_request)?;

    // `set_handle` 已经把唯一冲突转成了 `Error::Conflict`，这里直接交给
    // 统一的映射，不要在这一层再判断一次「是不是唯一冲突」。
    repo::users::set_handle(state.db.pool(), user.id, &handle)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(json!({ "ok": true, "handle": handle })))
}

/// 用于抹平「账号不存在」的耗时。首次调用时算一次，之后复用。
static DUMMY_HASH: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

async fn dummy_hash() -> String {
    DUMMY_HASH
        .get_or_init(|| async {
            auth::hash_password("dummy-password-for-timing".to_string())
                .await
                .unwrap_or_default()
        })
        .await
        .clone()
}
