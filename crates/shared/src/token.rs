//! JWT 签发与校验。
//!
//! 放在 shared 而不是 api 里，是因为**网关也要验**：WS 握手时用的就是
//! 同一个 access token。两边各写一份验签逻辑，迟早在 `leeway`、`typ`
//! 校验这些细节上出现分歧，那种 bug 极难排查。

use chrono::Utc;
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub sid: String,
    pub typ: String,
    pub iat: i64,
    pub exp: i64,
}

pub const TYPE_ACCESS: &str = "access";
pub const TYPE_REFRESH: &str = "refresh";

pub fn issue(
    secret: &str,
    user_id: Uuid,
    session_id: Uuid,
    ttl_secs: i64,
) -> Result<(String, i64)> {
    let now = Utc::now().timestamp();
    let exp = now + ttl_secs;
    let claims = Claims {
        sub: user_id.to_string(),
        sid: session_id.to_string(),
        typ: TYPE_ACCESS.into(),
        iat: now,
        exp,
    };
    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| Error::Internal(format!("签发令牌失败：{e}")))?;
    Ok((token, exp * 1000))
}

pub fn verify(secret: &str, token: &str, expect: &str) -> Result<Claims> {
    let mut val = Validation::default();
    // 5 秒容差：多节点时钟不会完全同步，没有容差会出现「刚签发的令牌
    // 在另一台机器上被判过期」这种极难复现的问题。
    val.leeway = 5;
    let data = decode::<Claims>(token, &DecodingKey::from_secret(secret.as_bytes()), &val)
        .map_err(|_| Error::Unauthorized)?;
    if data.claims.typ != expect {
        return Err(Error::Unauthorized);
    }
    Ok(data.claims)
}

/// 从 `Authorization: Bearer xxx` 或原始 token 串解出用户。
pub fn verify_access(secret: &str, token: &str) -> Result<(Uuid, Uuid)> {
    let c = verify(secret, token, TYPE_ACCESS)?;
    let uid = Uuid::parse_str(&c.sub).map_err(|_| Error::Unauthorized)?;
    let sid = Uuid::parse_str(&c.sid).map_err(|_| Error::Unauthorized)?;
    Ok((uid, sid))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret-0123456789abcdef0123456789abcdef";

    #[test]
    fn roundtrip_yields_same_subject() {
        let uid = Uuid::now_v7();
        let sid = Uuid::now_v7();
        let (tok, exp) = issue(SECRET, uid, sid, 900).unwrap();
        let (u, s) = verify_access(SECRET, &tok).unwrap();
        assert_eq!(u, uid);
        assert_eq!(s, sid);
        assert!(exp > Utc::now().timestamp_millis());
    }

    #[test]
    fn type_is_enforced() {
        let (tok, _) = issue(SECRET, Uuid::now_v7(), Uuid::now_v7(), 60).unwrap();
        assert!(verify(SECRET, &tok, TYPE_REFRESH).is_err());
    }

    #[test]
    fn other_secret_fails() {
        let (tok, _) = issue(SECRET, Uuid::now_v7(), Uuid::now_v7(), 60).unwrap();
        assert!(verify_access("another-secret-0123456789abcdef0123456", &tok).is_err());
    }
}
