//! 对象存储的只读校验：`HEAD` 拿元信息，`DELETE` 清理不合格对象。
//!
//! # 为什么这件事必须在服务端做
//!
//! 预签名 PUT 只签了 host，客户端传什么内容服务端一概不知。文件大小、
//! 真实 Content-Type、对象是否真的写进去了，只有问一次存储才知道。
//! 「客户端说它传了」不是事实——它可能传了一半就断了，也可能把 200MB
//! 的视频塞进头像位。
//!
//! # 为什么不用 SDK
//!
//! 需要的只有两个请求：`HEAD` 与 `DELETE`，都走同一个 SigV4 签名器。
//! 引一个 S3 SDK 换来的是几十个依赖和一套自己的重试语义，而这里想要的
//! 恰恰是**不做重试**：确认接口是同步的，重试应当由客户端决定。
//!
//! # 边界
//!
//! 这个模块不校验「对象内容是否恶意」——那不现实。它只保证三件事：
//! 对象存在、大小在签发时承诺的上限内、声明的类型与实际存的一致。
//! 真正的安全边界是 bucket 的私有读 + 白名单类型 + 下游渲染时的转码。

use chrono::{DateTime, Utc};
use im_shared::sigv4::{presign, Presign};
use im_shared::S3Config;
use uuid::Uuid;

use crate::state::Ctx;

/// 校验一次 `HEAD` 需要的元信息。字段都可能缺失：不是所有 S3 兼容实现
/// 都返回相同的头。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectMeta {
    pub size: Option<i64>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

/// `HEAD` 的三种结局。**必须区分「不存在」和「查询失败」**：前者是
/// 客户端还没传完（让它重试），后者是我们自己的存储出问题（别让客户端
/// 白等）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadResult {
    Found(ObjectMeta),
    Missing,
    /// 非 2xx/404 的状态码；`0` 表示请求根本没发出去（DNS/连接/超时）。
    Failed(u16),
}

/// 把 HTTP 响应翻译成结局。抽成纯函数是为了能穷举测试——真正的请求
/// 没法在单测里做。
pub fn classify(
    status: u16,
    size: Option<i64>,
    content_type: Option<String>,
    etag: Option<String>,
) -> HeadResult {
    match status {
        200..=299 => HeadResult::Found(ObjectMeta {
            size,
            content_type: content_type.map(|s| s.trim().to_ascii_lowercase()),
            etag,
        }),
        404 => HeadResult::Missing,
        other => HeadResult::Failed(other),
    }
}

/// 生成一次签名 URL。`method` 参与规范化请求，所以 GET / HEAD / DELETE
/// 是三个不同的签名，不能混用。
pub fn signed_url(
    s3: &S3Config,
    method: &str,
    key: &str,
    ttl_secs: u64,
    now: DateTime<Utc>,
) -> String {
    let path = format!("/{}/{}", s3.bucket, key);
    let signed = presign(&Presign {
        method,
        host: &s3.host(),
        path: &path,
        region: &s3.region,
        access_key: &s3.access_key,
        secret_key: &s3.secret_key,
        expires_secs: ttl_secs,
        now,
    });
    format!("{}{}", s3.endpoint.trim_end_matches('/'), signed)
}

/// 对象键的构造规则，只有这一处。`seed` 由调用方给（生产是 UUIDv7），
/// 这样单测可以固定输入。
pub fn build_key(prefix: &str, dir: &str, owner: Uuid, seed: Uuid, ext: &str) -> String {
    format!(
        "{}/{}/{}/{}.{}",
        prefix.trim_matches('/'),
        dir,
        owner,
        seed,
        ext
    )
}

/// 键的形态检查。键是我们自己生成的，按理不会不合规；但确认接口会
/// 把客户端传来的键拼进 URL，多一道检查不亏——尤其要挡住 `..` 与
/// 开头斜杠，它们能把路径指向 bucket 之外。
pub fn key_is_sane(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.starts_with('/')
        && !key.contains("..")
        && !key.contains('\\')
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

/// content-type 归一化：去掉参数（`; charset=utf-8`）、小写、去空格。
pub fn normalize_ct(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// 上传确认的判定。返回 `Ok` 表示可以标记 ready。
///
/// 三个规则，都刻意从宽或从严：
///
/// 1. **大小为 0 直接拒**。空对象能通过所有类型检查，最后变成一个
///    加载不出来的头像，排查成本远高于在这里拒掉。
/// 2. **超过签发时承诺的上限直接拒**。上限来自 uploads 行，不是当前配置。
/// 3. **类型不一致拒，但 `application/octet-stream` 放行**。客户端忘了
///    带 Content-Type 时存储会写成 octet-stream，这很常见且无害；反过来
///    声明 png 实际传 pdf 就必须拒——那是绕过白名单。
pub fn validate(declared_ct: &str, meta: &ObjectMeta, max_bytes: i64) -> Result<i64, &'static str> {
    let size = meta.size.ok_or("存储未返回对象大小，无法确认")?;
    if size <= 0 {
        return Err("对象为空，请重新上传");
    }
    if size > max_bytes {
        return Err("对象超过签发时声明的大小上限");
    }

    if let Some(reported) = meta.content_type.as_deref() {
        let reported = normalize_ct(reported);
        let declared = normalize_ct(declared_ct);
        if !reported.is_empty() && reported != "application/octet-stream" && reported != declared {
            return Err("实际类型与签发时声明的不一致");
        }
    }

    Ok(size)
}

pub async fn head(ctx: &Ctx, key: &str) -> HeadResult {
    let Some(s3) = ctx.cfg.s3.as_ref() else {
        return HeadResult::Failed(0);
    };
    let url = signed_url(s3, "HEAD", key, 60, Utc::now());
    match ctx.http.head(&url).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let size = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<i64>().ok());
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim_matches('"').to_string());
            classify(status, size, ct, etag)
        }
        Err(e) => {
            tracing::warn!(error = %e, key, "HEAD 对象失败");
            HeadResult::Failed(0)
        }
    }
}

/// 尽力删除。只在上传被判不合格时调用：把一个超限对象留在 bucket 里，
/// 它就会一直占着空间且没人引用。
///
/// 失败只记日志：删除不是业务成功的必要条件，而且 bucket 的生命周期
/// 规则是最后一道兜底。
pub async fn delete(ctx: &Ctx, key: &str) -> bool {
    let Some(s3) = ctx.cfg.s3.as_ref() else {
        return false;
    };
    let url = signed_url(s3, "DELETE", key, 60, Utc::now());
    match ctx.http.delete(&url).send().await {
        Ok(resp) if resp.status().is_success() || resp.status().as_u16() == 404 => true,
        Ok(resp) => {
            tracing::warn!(status = resp.status().as_u16(), key, "删除不合格对象失败");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, key, "删除不合格对象失败");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(size: Option<i64>, ct: Option<&str>) -> ObjectMeta {
        ObjectMeta {
            size,
            content_type: ct.map(|s| s.to_string()),
            etag: None,
        }
    }

    #[test]
    fn classify_separates_missing_from_failed() {
        assert_eq!(
            classify(200, Some(123), Some("image/png".into()), Some("abc".into())),
            HeadResult::Found(ObjectMeta {
                size: Some(123),
                content_type: Some("image/png".into()),
                etag: Some("abc".into()),
            })
        );
        assert_eq!(classify(404, None, None, None), HeadResult::Missing);
        assert_eq!(classify(403, None, None, None), HeadResult::Failed(403));
        assert_eq!(classify(0, None, None, None), HeadResult::Failed(0));
    }

    #[test]
    fn empty_object_is_rejected() {
        assert!(validate("image/png", &meta(Some(0), Some("image/png")), 20).is_err());
    }

    #[test]
    fn oversize_is_rejected_against_declared_limit() {
        assert!(validate("image/png", &meta(Some(21), Some("image/png")), 20).is_err());
        assert_eq!(
            validate("image/png", &meta(Some(20), Some("image/png")), 20).unwrap(),
            20
        );
    }

    #[test]
    fn missing_size_is_not_a_silent_pass() {
        assert!(validate("image/png", &meta(None, Some("image/png")), 20).is_err());
    }

    #[test]
    fn type_mismatch_is_rejected() {
        // 声明 png、实际 pdf：这是拿白名单当摆设
        assert!(validate("image/png", &meta(Some(10), Some("application/pdf")), 20).is_err());
    }

    #[test]
    fn octet_stream_is_tolerated_because_clients_often_omit_the_header() {
        let m = meta(Some(10), Some("application/octet-stream"));
        assert_eq!(validate("image/png", &m, 20).unwrap(), 10);
        // 完全没有 Content-Type 也一样
        let m = meta(Some(10), None);
        assert_eq!(validate("image/png", &m, 20).unwrap(), 10);
    }

    #[test]
    fn content_type_parameters_are_stripped() {
        let m = meta(Some(10), Some("image/png; charset=binary"));
        assert_eq!(validate("image/png", &m, 20).unwrap(), 10);
        assert_eq!(normalize_ct("IMAGE/PNG ; charset=utf-8"), "image/png");
    }

    #[test]
    fn key_shape_is_validated() {
        let owner = Uuid::nil();
        let key = build_key("/im/", "avatar", owner, Uuid::nil(), "png");
        assert_eq!(
            key,
            "im/avatar/00000000-0000-0000-0000-000000000000/00000000-0000-0000-0000-000000000000.png"
        );
        assert!(key_is_sane(&key));

        assert!(!key_is_sane(""));
        assert!(!key_is_sane("/im/a.png"));
        assert!(!key_is_sane("im/../../etc/passwd"));
        assert!(!key_is_sane("im/a b.png"));
        assert!(!key_is_sane(&"a".repeat(513)));
    }

    #[test]
    fn signed_url_differs_per_method() {
        let s3 = S3Config {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "im".into(),
            region: "us-east-1".into(),
            access_key: "minio".into(),
            secret_key: "minio123".into(),
            public_base: None,
            path_prefix: "im".into(),
        };
        let now = Utc::now();
        let h = signed_url(&s3, "HEAD", "im/a.png", 60, now);
        let d = signed_url(&s3, "DELETE", "im/a.png", 60, now);
        assert!(h.starts_with("http://127.0.0.1:9000/im/im/a.png?"));
        assert_ne!(h, d);
    }
}
