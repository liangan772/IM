//! 身份与登录态。
//!
//! 唯一性靠 `lower(handle)` / `lower(email)` 的部分唯一索引保证，应用层不做
//! 「先查再插」——那是竞态。插入直接交给数据库，撞了就返回 `Conflict`。

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{SessionRow, UserRow};

pub struct NewUser<'a> {
    pub id: Uuid,
    pub handle: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub display_name: &'a str,
}

pub async fn create(pool: &PgPool, u: NewUser<'_>) -> Result<UserRow> {
    let row = sqlx::query_as::<_, UserRow>(
        r#"
        INSERT INTO users (id, handle, email, password_hash, display_name)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING id, handle, email, password_hash, display_name,
                  avatar_key, status, guild_created_count, created_at, updated_at
        "#,
    )
    .bind(u.id)
    .bind(u.handle)
    .bind(u.email)
    .bind(u.password_hash)
    .bind(u.display_name)
    .fetch_one(pool)
    .await
    .map_err(|e| {
        let err = Error::Db(e);
        if err.is_unique_violation() {
            Error::conflict("handle 或 email 已被占用")
        } else {
            err
        }
    })?;
    Ok(row)
}

pub async fn by_handle(pool: &PgPool, handle: &str) -> Result<Option<UserRow>> {
    sqlx::query_as::<_, UserRow>(
        r#"
        SELECT id, handle, email, password_hash, display_name,
               avatar_key, status, guild_created_count, created_at, updated_at
        FROM users
        WHERE lower(handle) = lower($1) AND deleted_at IS NULL
        "#,
    )
    .bind(handle)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn by_email(pool: &PgPool, email: &str) -> Result<Option<UserRow>> {
    sqlx::query_as::<_, UserRow>(
        r#"
        SELECT id, handle, email, password_hash, display_name,
               avatar_key, status, guild_created_count, created_at, updated_at
        FROM users
        WHERE lower(email) = lower($1) AND deleted_at IS NULL
        "#,
    )
    .bind(email)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn by_id(pool: &PgPool, id: Uuid) -> Result<Option<UserRow>> {
    sqlx::query_as::<_, UserRow>(
        r#"
        SELECT id, handle, email, password_hash, display_name,
               avatar_key, status, guild_created_count, created_at, updated_at
        FROM users
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn get(pool: &PgPool, id: Uuid) -> Result<UserRow> {
    by_id(pool, id).await?.ok_or(Error::NotFound)
}

pub async fn is_active(pool: &PgPool, id: Uuid) -> Result<bool> {
    let r: Option<(String,)> =
        sqlx::query_as("SELECT status FROM users WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;
    Ok(matches!(r.as_ref().map(|s| s.0.as_str()), Some("active")))
}

/// 建会话。`refresh_hash` 是 refresh token 的 SHA-256，库里不存明文。
pub async fn create_session(
    pool: &PgPool,
    id: Uuid,
    user_id: Uuid,
    refresh_hash: &str,
    ua: Option<&str>,
    ip: Option<&str>,
    expires_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO user_sessions (id, user_id, refresh_hash, ua, ip, expires_at)
        VALUES ($1, $2, $3, $4, $5::inet, $6)
        "#,
    )
    .bind(id)
    .bind(user_id)
    .bind(refresh_hash)
    .bind(ua)
    .bind(ip)
    .bind(expires_at)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

pub async fn session_by_hash(pool: &PgPool, refresh_hash: &str) -> Result<Option<SessionRow>> {
    sqlx::query_as::<_, SessionRow>(
        r#"
        SELECT id, user_id, refresh_hash, expires_at, revoked_at
        FROM user_sessions
        WHERE refresh_hash = $1
        "#,
    )
    .bind(refresh_hash)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn revoke_session(pool: &PgPool, id: Uuid) -> Result<()> {
    sqlx::query("UPDATE user_sessions SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL")
        .bind(id)
        .execute(pool)
        .await
        .map_err(Error::Db)?;
    Ok(())
}

/// 吊销某用户全部会话。改密码、封号时必须调，否则旧 refresh token
/// 还能一路续到过期。
pub async fn revoke_all_sessions(pool: &PgPool, user_id: Uuid) -> Result<u64> {
    let r = sqlx::query(
        "UPDATE user_sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

/// 会话是否仍然有效：未吊销、未过期。
///
/// 注意这里**不查 users.status**：状态校验在鉴权中间件里单独做，
/// 因为封号应该立即生效，而会话表可能还没被清理。
pub fn session_is_valid(s: &SessionRow, now: DateTime<Utc>) -> bool {
    s.revoked_at.is_none() && s.expires_at > now
}

pub async fn set_handle(pool: &PgPool, id: Uuid, handle: &str) -> Result<()> {
    sqlx::query("UPDATE users SET handle = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(handle)
        .execute(pool)
        .await
        .map_err(|e| {
            let err = Error::Db(e);
            if err.is_unique_violation() {
                Error::conflict("handle 已被占用")
            } else {
                err
            }
        })?;
    Ok(())
}

/// 改资料。`avatar_key` 传 `""` 表示清除头像——用一个空串而不是
/// `Option<Option<&str>>`：后者在 JSON 里需要「字段缺失」和「字段为 null」
/// 两种语义，而从 HTTP 请求体里这两者根本区分不开（`null` 和缺失都会被
/// serde 反序列化成 `None`）。
pub async fn update_profile(
    pool: &PgPool,
    id: Uuid,
    display_name: Option<&str>,
    avatar_key: Option<&str>,
) -> Result<UserRow> {
    let avatar_is_clear = avatar_key.map(|s| s.is_empty()).unwrap_or(false);
    sqlx::query_as::<_, UserRow>(
        r#"
        UPDATE users
        SET display_name = COALESCE($2, display_name),
            avatar_key   = CASE WHEN $4 THEN NULL ELSE COALESCE($3, avatar_key) END,
            updated_at   = now()
        WHERE id = $1
        RETURNING id, handle, email, password_hash, display_name, avatar_key,
                  status, guild_created_count, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(display_name)
    .bind(avatar_key)
    .bind(avatar_is_clear)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)?
    .ok_or(Error::NotFound)
}
