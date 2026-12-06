//! 文件上传：签发一次性上传地址，并在上传完成后做一次确认。
//!
//! # 为什么是预签名而不是反向代理上传
//!
//! 走我们的进程上传意味着：大文件要穿过 axum 的 body limit（1MB）、
//! 要占一个 tokio worker 直到读完、要再转发一次到对象存储。三件事都不划算，
//! 而且第三条会把「存储慢」变成「接口慢」。
//!
//! 预签名把上传路径整个绕开业务进程：服务端只签一个「5 分钟内、只能 PUT
//! 这一个 key」的 URL，客户端直接传给存储。代价是**服务端在上传那一刻
//! 看不到内容**——所以文件名、类型都在签发时定死，客户端改不了 key。
//!
//! # 确认这一步补的是什么
//!
//! 签发只证明「我允许你写这个 key」，不证明「你真的写了」。中间可能断线、
//! 可能写了一半、可能塞了一个 200MB 的视频。`POST /v1/uploads/confirm`
//! 对存储发一次签名 `HEAD`，把**实际大小与实际类型**跟签发时的承诺对一遍：
//!
//! * 对不上 → 标记 `rejected`，并尽力把对象删掉；
//! * 对得上 → 标记 `ready`，业务侧之后引用这个 key 才有依据。
//!
//! 确认是**幂等**的：已 ready 的对象再确认一次直接返回原结果，不会重复
//! HEAD。客户端可以在网络超时后放心重试。
//!
//! # 仍然没做的
//!
//! 大小上限只能在事后判断（预签名 PUT 无法携带 `content-length-range`，
//! 那是 POST policy 的能力）。理论上客户端可以先把 500MB 传上去再被拒，
//! 带宽已经花掉了。要在事前卡住，得靠 bucket policy 或反向代理的请求体
//! 上限——这是部署决定，代码里不假装能做到。

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_db::repo;
use im_db::repo::uploads::NewUpload;
use im_shared::sigv4::{presign, Presign};
use im_shared::S3Config;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::Ctx;
use crate::storage::{self, HeadResult};

/// 上传地址有效期。5 分钟足够客户端开始传输——它只是「拿到 URL 到发出
/// 第一个字节」的窗口，不是传输本身的时限（S3 只在请求到达时校验签名）。
const UPLOAD_TTL_SECS: u64 = 300;

/// 单文件上限。声明在这里，同时写进 uploads 行——确认时用的是行里的值。
const MAX_BYTES: i64 = 20 * 1024 * 1024;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/uploads/presign", post(presign_upload))
        .route("/uploads/confirm", post(confirm_upload))
}

/// 允许的用途。每个用途对应一个 key 前缀，互相不能在路径上串门。
fn kind_dir(kind: &str) -> Option<&'static str> {
    match kind {
        "avatar" => Some("avatar"),
        "post" => Some("post"),
        "file" => Some("file"),
        _ => None,
    }
}

/// content-type → 扩展名。
///
/// **白名单，不是黑名单**：黑名单永远漏（`text/html` 能当 XSS 载体、
/// `image/svg+xml` 能内嵌脚本），而白名单的代价只是「要支持新格式时
/// 改一行」。扩展名由类型决定、不由文件名决定——`a.php.png` 这种双扩展名
/// 是存储桶被打穿的经典路径。
fn ext_for(content_type: &str, kind: &str) -> Option<&'static str> {
    match content_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        // 头像只收图片：把 pdf 当头像传上去，渲染侧要处理一大堆兜底分支
        _ if kind == "avatar" => None,
        "application/pdf" => Some("pdf"),
        "video/mp4" => Some("mp4"),
        "text/plain" => Some("txt"),
        "application/zip" => Some("zip"),
        _ => None,
    }
}

#[derive(Deserialize)]
pub struct PresignReq {
    /// `avatar` | `post` | `file`
    pub kind: String,
    pub content_type: String,
}

async fn presign_upload(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<PresignReq>,
) -> Result<Json<Value>, ApiError> {
    let Some(s3) = state.cfg.s3.as_ref() else {
        // 503 而不是 404：路由是存在的，只是这个部署没配存储。
        // 客户端应当据此隐藏上传入口，而不是以为接口写错了。
        return Err(ApiError::unavailable("对象存储未配置，上传功能未启用"));
    };

    let kind = req.kind.trim();
    let dir =
        kind_dir(kind).ok_or_else(|| ApiError::bad_request("kind 只能是 avatar / post / file"))?;

    let ct = req.content_type.trim().to_ascii_lowercase();
    let ext = ext_for(&ct, kind).ok_or_else(|| {
        ApiError::bad_request(format!(
            "不支持的类型 {ct}（头像只接受 png / jpeg / webp / gif）"
        ))
    })?;

    // key 完全由服务端生成：用户 ID 隔离目录，随机名杜绝覆盖写。
    // 客户端没有任何途径影响它——`filename` 字段根本不存在，因为一旦
    // 允许客户端决定路径，就要处理 `../`、绝对路径、同名覆盖三类问题，
    // 而「用不用原名」对体验几乎没有影响。
    let key = storage::build_key(&s3.path_prefix, dir, user.id, Uuid::now_v7(), ext);

    // 先落一笔 pending 再签名。顺序不能反：签完名却写库失败，客户端会
    // 拿着一个**永远确认不了**的 URL 去上传——它看起来成功了，实际上
    // 业务侧永远引用不了这个对象。
    let upload = repo::uploads::create_pending(
        state.db.pool(),
        NewUpload {
            id: Uuid::now_v7(),
            owner_id: user.id,
            object_key: &key,
            kind,
            content_type: &ct,
            max_bytes: MAX_BYTES,
        },
    )
    .await
    .map_err(ApiError::from)?;

    let signed = signed_put(s3, &key);

    Ok(Json(json!({
        "upload_id": upload.id,
        "method": "PUT",
        // 客户端必须原样使用这个 URL：改动任何一个字节（包括重新编码）
        // 都会让签名失效。
        "upload_url": format!("{}{}", s3.endpoint.trim_end_matches('/'), signed),
        "object_key": key,
        "public_url": s3.public_url(&key),
        "content_type": ct,
        "expires_in": UPLOAD_TTL_SECS,
        // 客户端要在 PUT 时带上同一个 Content-Type。SigV4 只签了 host，
        // 所以这里不参与验签，但存储侧会用它作为对象元信息——确认时
        // 会拿它跟实际存储比对。
        "max_bytes": MAX_BYTES,
        // 上传完成后调一次，把「客户端说传了」变成「存储说存在」。
        "confirm_path": "/v1/uploads/confirm",
    })))
}

fn signed_put(s3: &S3Config, key: &str) -> String {
    let path = format!("/{}/{}", s3.bucket, key);
    presign(&Presign {
        method: "PUT",
        host: &s3.host(),
        path: &path,
        region: &s3.region,
        access_key: &s3.access_key,
        secret_key: &s3.secret_key,
        expires_secs: UPLOAD_TTL_SECS,
        now: Utc::now(),
    })
}

#[derive(Deserialize)]
pub struct ConfirmReq {
    pub object_key: String,
}

async fn confirm_upload(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<ConfirmReq>,
) -> Result<Json<Value>, ApiError> {
    let s3 = state
        .cfg
        .s3
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("对象存储未配置，上传功能未启用"))?;

    let key = req.object_key.trim();
    if !storage::key_is_sane(key) {
        return Err(ApiError::bad_request("object_key 形态非法"));
    }

    // 按「键 + 所有者」查。查不到一律 404，不区分「不存在」和「不是你的」——
    // 响应差异本身就是一次越权探测。
    let row = repo::uploads::by_key_for_owner(state.db.pool(), key, user.id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::not_found("没有这条上传记录：object_key 必须是本次签发返回的那个")
        })?;

    match row.status.as_str() {
        "ready" => return Ok(Json(ready_dto(&row, s3))),
        "rejected" => return Err(ApiError::conflict("这条上传已被判不合格，请重新签发并上传")),
        "expired" => return Err(ApiError::conflict("上传记录已过期，请重新签发")),
        _ => {}
    }

    match storage::head(&state, key).await {
        HeadResult::Missing => Err(ApiError::conflict(
            "对象还没有出现在存储里：请等 PUT 返回成功后再确认",
        )),
        HeadResult::Failed(0) => Err(ApiError::bad_gateway("无法连接对象存储，请稍后重试")),
        HeadResult::Failed(code) => Err(ApiError::bad_gateway(format!(
            "对象存储返回 {code}，无法确认"
        ))),
        HeadResult::Found(meta) => match storage::validate(&row.content_type, &meta, row.max_bytes)
        {
            Ok(size) => {
                let updated =
                    repo::uploads::mark_ready(state.db.pool(), key, size, meta.etag.as_deref())
                        .await
                        .map_err(ApiError::from)?;
                // None 只可能来自并发确认：另一个请求先把它标成 ready 了。
                // 这时重查一次拿最终结果，而不是把旧行返回给客户端。
                let row = match updated {
                    Some(r) => r,
                    None => repo::uploads::by_key_for_owner(state.db.pool(), key, user.id)
                        .await
                        .map_err(ApiError::from)?
                        .unwrap_or(row),
                };
                Ok(Json(ready_dto(&row, s3)))
            }
            Err(reason) => {
                repo::uploads::mark_rejected(state.db.pool(), key)
                    .await
                    .map_err(ApiError::from)?;
                // 删除是尽力而为：删不掉也只是留个孤儿对象，bucket 的
                // 生命周期规则会兜底。但不能因为删除失败就返回 500——
                // 用户需要知道的是「这次上传不合格」。
                if !storage::delete(&state, key).await {
                    tracing::warn!(key, "不合格对象未能删除，等待生命周期规则清理");
                }
                Err(ApiError::bad_request(format!(
                    "{reason}；对象已作废，请重新签发并上传"
                )))
            }
        },
    }
}

fn ready_dto(row: &im_db::models::UploadRow, s3: &S3Config) -> Value {
    json!({
        "ok": true,
        "upload_id": row.id,
        "object_key": row.object_key,
        "kind": row.kind,
        "content_type": row.content_type,
        "size": row.size_bytes,
        "etag": row.etag,
        "public_url": s3.public_url(&row.object_key),
        "confirmed_at": row.confirmed_at.map(|t| t.timestamp_millis()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_kind_is_rejected() {
        assert!(kind_dir("exec").is_none());
        assert!(kind_dir("").is_none());
        assert_eq!(kind_dir("avatar"), Some("avatar"));
    }

    #[test]
    fn avatar_rejects_non_image_types() {
        assert_eq!(ext_for("image/png", "avatar"), Some("png"));
        assert_eq!(ext_for("application/pdf", "avatar"), None);
        assert_eq!(ext_for("text/plain", "avatar"), None);
    }

    #[test]
    fn non_avatar_accepts_documents() {
        assert_eq!(ext_for("application/pdf", "post"), Some("pdf"));
        assert_eq!(ext_for("video/mp4", "file"), Some("mp4"));
    }

    #[test]
    fn html_and_svg_are_not_allowed_only_whitelist_passes() {
        // 这两个是「上传即 XSS」的经典载体，必须在白名单外
        assert_eq!(ext_for("text/html", "file"), None);
        assert_eq!(ext_for("image/svg+xml", "file"), None);
        assert_eq!(ext_for("application/x-sh", "file"), None);
    }

    #[test]
    fn extension_comes_from_type_not_filename() {
        // 类型决定扩展名：`a.php.png` 的 filename 根本进不来这个函数
        assert_eq!(ext_for("image/png", "file"), Some("png"));
    }

    #[test]
    fn presigned_put_targets_bucket_and_key() {
        let s3 = S3Config {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "im".into(),
            region: "us-east-1".into(),
            access_key: "minio".into(),
            secret_key: "minio123".into(),
            public_base: None,
            path_prefix: "im".into(),
        };
        let url = signed_put(&s3, "im/avatar/u1/a.png");
        assert!(url.starts_with("/im/im/avatar/u1/a.png?X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    }
}
