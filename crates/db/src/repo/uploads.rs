//! 上传签发与确认。
//!
//! # 为什么签发时要落库
//!
//! 预签名 URL 是无状态的：服务端签完就忘，客户端拿着它去写对象存储。
//! 如果确认接口只凭「key 长得像我们的格式」就替客户端去 HEAD，那么任何
//! 人都能让服务端对**任意对象**做一次探测——包括别人的私有对象。落一条
//! `pending` 记录，确认时按 `(object_key, owner_id)` 反查，签发的对象才
//! 认，这是唯一可靠的凭据。
//!
//! # 为什么 max_bytes 存在行里
//!
//! 上限是签发时承诺给客户端的（响应里的 `max_bytes`）。如果确认时读当前
//! 配置，改一次配置会让**在途**的上传突然判失败。承诺要跟着单据走。

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::UploadRow;

pub struct NewUpload<'a> {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub object_key: &'a str,
    pub kind: &'a str,
    pub content_type: &'a str,
    pub max_bytes: i64,
}

const COLS: &str = "id, owner_id, object_key, kind, content_type, max_bytes,
                    size_bytes, etag, status, created_at, confirmed_at";

pub async fn create_pending(pool: &PgPool, u: NewUpload<'_>) -> Result<UploadRow> {
    sqlx::query_as::<_, UploadRow>(&format!(
        r#"
        INSERT INTO uploads (id, owner_id, object_key, kind, content_type, max_bytes)
        VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING {COLS}
        "#
    ))
    .bind(u.id)
    .bind(u.owner_id)
    .bind(u.object_key)
    .bind(u.kind)
    .bind(u.content_type)
    .bind(u.max_bytes)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)
}

/// 按「对象键 + 所有者」查。查不到就当作不存在——不区分「别人的 key」
/// 和「不存在的 key」，否则响应差异本身就是一次越权探测。
pub async fn by_key_for_owner(
    pool: &PgPool,
    object_key: &str,
    owner_id: Uuid,
) -> Result<Option<UploadRow>> {
    sqlx::query_as::<_, UploadRow>(&format!(
        r#"
        SELECT {COLS} FROM uploads
        WHERE object_key = $1 AND owner_id = $2
        "#
    ))
    .bind(object_key)
    .bind(owner_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 标记确认成功。只从 `pending` 迁移：重复确认是幂等的（返回当前行），
/// 但**不能**把 rejected / expired 洗回 ready——那等于绕过了拒绝理由。
pub async fn mark_ready(
    pool: &PgPool,
    object_key: &str,
    size_bytes: i64,
    etag: Option<&str>,
) -> Result<Option<UploadRow>> {
    sqlx::query_as::<_, UploadRow>(&format!(
        r#"
        UPDATE uploads
        SET status = 'ready', size_bytes = $2, etag = $3, confirmed_at = now()
        WHERE object_key = $1 AND status = 'pending'
        RETURNING {COLS}
        "#
    ))
    .bind(object_key)
    .bind(size_bytes)
    .bind(etag)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn mark_rejected(pool: &PgPool, object_key: &str) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE uploads SET status = 'rejected', confirmed_at = now()
        WHERE object_key = $1 AND status = 'pending'
        "#,
    )
    .bind(object_key)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 清理长时间没确认的签发记录。它们对应的对象可能压根没上传，也可能
/// 传了但客户端崩了——两种情况服务端都无从判断，只能让记录过期。
/// 对象本身交给 bucket 的生命周期规则清理（服务端没有删对象的权限）。
pub async fn expire_stale(pool: &PgPool, older_than_hours: i32) -> Result<u64> {
    let r = sqlx::query(
        r#"
        UPDATE uploads SET status = 'expired'
        WHERE status = 'pending' AND created_at < now() - make_interval(hours => $1)
        "#,
    )
    .bind(older_than_hours)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

/// 管理后台概览用：最近 N 天确认成功的数量。
pub async fn ready_since(pool: &PgPool, hours: i32) -> Result<i64> {
    let r: (i64,) = sqlx::query_as(
        r#"
        SELECT count(*) FROM uploads
        WHERE status = 'ready' AND confirmed_at > now() - make_interval(hours => $1)
        "#,
    )
    .bind(hours)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;
    Ok(r.0)
}

/// 供管理后台展示「这条上传是什么时候确认的」。
pub async fn recent(pool: &PgPool, limit: i64) -> Result<Vec<UploadRow>> {
    sqlx::query_as::<_, UploadRow>(&format!(
        r#"
        SELECT {COLS} FROM uploads
        WHERE status = 'ready'
        ORDER BY confirmed_at DESC NULLS LAST
        LIMIT $1
        "#
    ))
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 时间戳只用于展示，避免调用方各自 format。
pub fn confirmed_at_text(u: &UploadRow) -> Option<String> {
    u.confirmed_at.map(|t: DateTime<Utc>| t.to_rfc3339())
}
