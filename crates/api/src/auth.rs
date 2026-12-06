//! 认证：JWT 访问令牌 + 一次性 refresh + Argon2id 口令哈希。
//!
//! # 两条设计取舍
//!
//! **1. 访问令牌不查库。** JWT 里带 `sid`（会话 ID），验签通过就放行。
//! 代价是令牌有效期内无法「立即踢人」，所以有效期压到 15 分钟，并且封号
//! 时会调 `revoke_all_sessions`——真正的拦截点在 refresh 那一跳。要秒级
//! 踢人就得每次请求查 Redis 会话，这会把 P99 抬上去，不值得。
//!
//! **2. 口令哈希必须离开 reactor 线程。** Argon2id 按默认参数跑一次约 30–60ms，
//! 直接 `await` 在 handler 里会把整个 tokio worker 卡死几十毫秒。所有
//! `hash`/`verify` 都走 `spawn_blocking`。

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use rand::RngCore;
use uuid::Uuid;

use im_shared::{crypto, Config, Error, Result};

use crate::state::Ctx;

/// 直接复用 shared 的 Claims，避免两份结构体字段漂移。
pub use im_shared::token::Claims;

/// 已认证用户。handler 参数里写它，就等于声明「这个接口需要登录」。
#[derive(Debug, Clone, Copy)]
pub struct AuthUser {
    pub id: Uuid,
    pub session_id: Uuid,
}

impl AuthUser {
    pub fn user_id(&self) -> Uuid {
        self.id
    }
}

pub fn issue_access(cfg: &Config, user_id: Uuid, session_id: Uuid) -> Result<(String, i64)> {
    im_shared::token::issue(&cfg.jwt_secret, user_id, session_id, cfg.access_ttl_secs)
}

/// 生成 refresh token：明文返回给客户端，库里只存 SHA-256。
/// 这样即使库被拖走，攻击者也拿不到可用的 refresh。
pub fn new_refresh() -> (String, String) {
    let token = crypto::random_token(32);
    let hash = crypto::sha256_hex(token.as_bytes());
    (token, hash)
}

pub fn verify_token(cfg: &Config, token: &str, expect: &str) -> Result<Claims> {
    im_shared::token::verify(&cfg.jwt_secret, token, expect)
}

pub async fn hash_password(password: String) -> Result<String> {
    if password.chars().count() < 8 {
        return Err(Error::invalid("口令至少 8 个字符"));
    }
    tokio::task::spawn_blocking(move || {
        let mut salt_bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt_bytes);
        let salt = SaltString::encode_b64(&salt_bytes)
            .map_err(|e| Error::Internal(format!("生成盐失败：{e}")))?;
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| Error::Internal(format!("口令哈希失败：{e}")))
    })
    .await
    .map_err(|e| Error::Internal(format!("哈希任务失败：{e}")))?
}

pub async fn verify_password(password: String, hash: String) -> Result<bool> {
    tokio::task::spawn_blocking(move || {
        let parsed = match PasswordHash::new(&hash) {
            Ok(p) => p,
            Err(e) => return Err(Error::Internal(format!("口令哈希格式非法：{e}"))),
        };
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    })
    .await
    .map_err(|e| Error::Internal(format!("校验任务失败：{e}")))?
}

impl FromRequestParts<Ctx> for AuthUser {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Ctx,
    ) -> std::result::Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or((StatusCode::UNAUTHORIZED, "缺少 Authorization 头"))?;

        let token = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .ok_or((StatusCode::UNAUTHORIZED, "凭证格式应为 Bearer <token>"))?;

        let claims = verify_token(&state.cfg, token, "access")
            .map_err(|_| (StatusCode::UNAUTHORIZED, "令牌无效或已过期"))?;

        let user_id =
            Uuid::parse_str(&claims.sub).map_err(|_| (StatusCode::UNAUTHORIZED, "令牌主体非法"))?;
        let session_id =
            Uuid::parse_str(&claims.sid).map_err(|_| (StatusCode::UNAUTHORIZED, "令牌会话非法"))?;

        Ok(AuthUser {
            id: user_id,
            session_id,
        })
    }
}

/// 可选认证。证书验真这类接口匿名可用，但登录了就要记录「是谁在验」。
pub struct MaybeAuth(pub Option<AuthUser>);

impl FromRequestParts<Ctx> for MaybeAuth {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Ctx,
    ) -> std::result::Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());

        let Some(header) = header else {
            return Ok(MaybeAuth(None));
        };
        let Some(token) = header.strip_prefix("Bearer ") else {
            return Ok(MaybeAuth(None));
        };
        match verify_token(&state.cfg, token, "access") {
            Ok(c) => {
                let id = Uuid::parse_str(&c.sub).ok();
                let sid = Uuid::parse_str(&c.sid).ok();
                Ok(MaybeAuth(match (id, sid) {
                    (Some(id), Some(sid)) => Some(AuthUser {
                        id,
                        session_id: sid,
                    }),
                    _ => None,
                }))
            }
            Err(_) => Ok(MaybeAuth(None)),
        }
    }
}

/// 校验口令强度。返回第一个不满足的条件，前端可以据此给出具体提示。
pub fn check_password_strength(p: &str) -> std::result::Result<(), &'static str> {
    if p.chars().count() < 8 {
        return Err("口令至少 8 个字符");
    }
    if p.chars().count() > 128 {
        return Err("口令不得超过 128 个字符");
    }
    if p.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err("口令不能全是字母");
    }
    Ok(())
}

pub fn check_handle(h: &str) -> std::result::Result<(), &'static str> {
    let n = h.chars().count();
    if !(2..=32).contains(&n) {
        return Err("handle 长度须为 2–32");
    }
    if !h.chars().next().unwrap().is_ascii_alphanumeric() {
        return Err("handle 必须以字母或数字开头");
    }
    if !h
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err("handle 只能包含字母、数字、下划线、连字符、点");
    }
    Ok(())
}

/// 给测试与本地开发用：直接从配置签发一对令牌。
pub fn dev_pair(cfg: &Config, user: Uuid) -> (String, String, i64) {
    let sid = Uuid::now_v7();
    let (token, exp) = issue_access(cfg, user, sid).expect("签发失败");
    let (refresh, _hash) = new_refresh();
    (token, refresh, exp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let mut c = Config::from_env();
        c.jwt_secret = "test-secret-0123456789abcdef0123456789abcdef".into();
        c
    }

    #[test]
    fn handle_rules_reject_obvious_bad_input() {
        assert!(check_handle("ab").is_ok());
        assert!(check_handle("a").is_err());
        assert!(check_handle("_abc").is_err(), "不能以下划线开头");
        assert!(check_handle("has space").is_err());
        assert!(check_handle("中文名字").is_err());
    }

    #[test]
    fn password_strength_is_enforced() {
        assert!(check_password_strength("short").is_err());
        assert!(check_password_strength("allletters").is_err());
        assert!(check_password_strength("pass1234").is_ok());
    }

    #[test]
    fn access_token_is_scoped_to_type() {
        let c = cfg();
        let uid = Uuid::now_v7();
        let (tok, _) = issue_access(&c, uid, Uuid::now_v7()).unwrap();
        assert!(verify_token(&c, &tok, "access").is_ok());
        // 拿 access 冒充 refresh 必须失败
        assert!(verify_token(&c, &tok, "refresh").is_err());
    }

    #[test]
    fn token_from_another_secret_is_rejected() {
        let c = cfg();
        let (tok, _) = issue_access(&c, Uuid::now_v7(), Uuid::now_v7()).unwrap();
        let mut other = cfg();
        other.jwt_secret = "another-secret-0123456789abcdef0123456789ab".into();
        assert!(verify_token(&other, &tok, "access").is_err());
    }

    #[tokio::test]
    async fn argon2_roundtrip() {
        let h = hash_password("pass1234".to_string()).await.unwrap();
        assert!(verify_password("pass1234".to_string(), h.clone())
            .await
            .unwrap());
        assert!(!verify_password("wrong".to_string(), h).await.unwrap());
    }

    #[tokio::test]
    async fn weak_password_rejected_before_hashing() {
        assert!(hash_password("short".to_string()).await.is_err());
    }

    #[test]
    fn refresh_token_is_stored_only_as_hash() {
        let (token, hash) = new_refresh();
        assert_eq!(hash, crypto::sha256_hex(token.as_bytes()));
        assert_ne!(token, hash);
    }
}
