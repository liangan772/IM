//! 证书签发：把快照规范化、摘要、签名。
//!
//! # 为什么签名的是「快照的规范化字节」而不是整行
//!
//! 证书要能离线验真：拿到一段 JSON 就能判断真伪，不需要连库。所以签名的
//! 对象必须是一个**自包含且字节确定**的东西。JSON 的对象键顺序在规范里
//! 是不保证的，不同语言序列化同一个 map 会得到不同字节，因此必须先按
//! RFC 8785（JCS）规范化，再对规范化结果做签名与摘要。
//!
//! 验真时同样流程：读快照 → JCS → SHA-256 → 比对 `payload_sha256` →
//! Ed25519 verify。少一步就等于没验。

use base64::Engine;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde_json::Value;

use im_shared::{Error, Result};

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

pub struct CertSigner {
    key_id: String,
    signing: SigningKey,
}

impl CertSigner {
    /// 从 `IM_CERT_SIGNING_KEY`（32 字节种子的 hex）加载。缺失时生成临时密钥
    /// 并告警——临时的只能用于开发，重启后旧证书全部验不过。
    pub fn from_env() -> Self {
        let key_id = std::env::var("IM_CERT_KEY_ID").unwrap_or_else(|_| "dev-1".to_string());
        match std::env::var("IM_CERT_SIGNING_KEY") {
            Ok(hex) => match decode_hex32(&hex) {
                Some(bytes) => Self {
                    key_id,
                    signing: SigningKey::from_bytes(&bytes),
                },
                None => {
                    tracing::error!("IM_CERT_SIGNING_KEY 不是 32 字节 hex，改用临时密钥");
                    Self::ephemeral(key_id)
                }
            },
            Err(_) => {
                tracing::warn!(
                    "IM_CERT_SIGNING_KEY 未配置，使用临时密钥（重启后既有证书将无法验真）"
                );
                Self::ephemeral(key_id)
            }
        }
    }

    fn ephemeral(key_id: String) -> Self {
        let mut seed = [0u8; 32];
        use rand::RngCore;
        rand::thread_rng().fill_bytes(&mut seed);
        Self {
            key_id,
            signing: SigningKey::from_bytes(&seed),
        }
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn public_key_b64(&self) -> String {
        B64.encode(self.signing.verifying_key().to_bytes())
    }

    /// 规范化 + 摘要 + 签名。返回 `(signature_b64, sha256_hex)`。
    pub fn sign(&self, snapshot: &Value) -> Result<(String, String)> {
        let canonical = serde_jcs::to_vec(snapshot)
            .map_err(|e| Error::Internal(format!("快照规范化失败：{e}")))?;
        let digest = im_shared::crypto::sha256_hex(&canonical);
        let sig = self.signing.sign(&canonical);
        Ok((B64.encode(sig.to_bytes()), digest))
    }
}

/// 离线验真：给定快照、摘要、签名，判断是否由对应公钥签出。
pub fn verify(
    snapshot: &Value,
    payload_sha256: &str,
    signature_b64: &str,
    public_key_b64: &str,
) -> bool {
    let Ok(canonical) = serde_jcs::to_vec(snapshot) else {
        return false;
    };
    if im_shared::crypto::sha256_hex(&canonical) != payload_sha256 {
        return false;
    }
    let Ok(pk_bytes) = B64.decode(public_key_b64) else {
        return false;
    };
    let Ok(pk_arr): std::result::Result<[u8; 32], _> = pk_bytes.try_into() else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_arr) else {
        return false;
    };
    let Ok(sig_bytes) = B64.decode(signature_b64) else {
        return false;
    };
    let Ok(sig_arr): std::result::Result<[u8; 64], _> = sig_bytes.try_into() else {
        return false;
    };
    vk.verify_strict(&canonical, &Signature::from_bytes(&sig_arr))
        .is_ok()
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn signer() -> CertSigner {
        CertSigner {
            key_id: "t".into(),
            signing: SigningKey::from_bytes(&[7u8; 32]),
        }
    }

    #[test]
    fn sign_then_verify_roundtrip() {
        let s = signer();
        let snap = json!({"code": "QA-2512-7K3M9XQ2-H", "holder": "u1", "kind": "office"});
        let (sig, digest) = s.sign(&snap).unwrap();
        assert!(verify(&snap, &digest, &sig, &s.public_key_b64()));
    }

    #[test]
    fn tampering_any_field_invalidates() {
        let s = signer();
        let snap = json!({"code": "QA-2512-7K3M9XQ2-H", "holder": "u1", "kind": "office"});
        let (sig, digest) = s.sign(&snap).unwrap();

        let mut tampered = snap.clone();
        tampered["holder"] = json!("u2");
        assert!(!verify(&tampered, &digest, &sig, &s.public_key_b64()));
    }

    #[test]
    fn key_order_does_not_affect_signature() {
        // JCS 的意义：键序不同的等价 JSON 必须得到同一份规范化字节
        let a = json!({"b": 1, "a": 2});
        let b = json!({"a": 2, "b": 1});
        let s = signer();
        let (_, d1) = s.sign(&a).unwrap();
        let (_, d2) = s.sign(&b).unwrap();
        assert_eq!(d1, d2);
    }

    #[test]
    fn wrong_public_key_rejects() {
        let s = signer();
        let other = CertSigner {
            key_id: "o".into(),
            signing: SigningKey::from_bytes(&[9u8; 32]),
        };
        let snap = json!({"x": 1});
        let (sig, digest) = s.sign(&snap).unwrap();
        assert!(!verify(&snap, &digest, &sig, &other.public_key_b64()));
    }
}
