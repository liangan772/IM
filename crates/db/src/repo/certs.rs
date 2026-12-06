//! 证书。
//!
//! 两个物化结构必须同时维护，否则会出现「证书已吊销但 gate 还放行」：
//! * `certificates` —— 真相，带快照与签名；
//! * `cert_projection` —— 供 gate 判定的窄表（guild, holder, kind, active, valid_until）。
//!
//! 所有状态变更都通过本模块的函数做，**不允许**上层直接 `UPDATE certificates`
//! ——那样会漏掉投影同步和事件留痕。

use chrono::{DateTime, Utc};
use serde_json::Value as Json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{CertificateRow, ProjectionRow};

pub struct NewCert<'a> {
    pub id: Uuid,
    pub code: &'a str,
    pub kind: &'a str,
    pub template_id: Option<Uuid>,
    pub guild_id: Uuid,
    pub holder_user_id: Uuid,
    pub snapshot: Json,
    pub expires_at: Option<DateTime<Utc>>,
    pub signature: &'a str,
    pub key_id: &'a str,
    pub payload_sha256: &'a str,
}

/// 签发。`charter`（公会章程）一个公会只有一张，其余三类
/// `(guild_id, holder_user_id, kind)` 唯一一次——由部分唯一索引兜底。
pub async fn issue(conn: &mut PgConnection, c: NewCert<'_>) -> Result<CertificateRow> {
    let row = sqlx::query_as::<_, CertificateRow>(
        r#"
        INSERT INTO certificates
            (id, code, kind, template_id, guild_id, holder_user_id, status,
             snapshot, expires_at, signature, key_id, payload_sha256)
        VALUES ($1,$2,$3,$4,$5,$6,'issued',$7,$8,$9,$10,$11)
        RETURNING id, code, kind, template_id, guild_id, holder_user_id, status,
                  snapshot, issued_at, expires_at, revoked_at, signature, key_id, payload_sha256
        "#,
    )
    .bind(c.id)
    .bind(c.code)
    .bind(c.kind)
    .bind(c.template_id)
    .bind(c.guild_id)
    .bind(c.holder_user_id)
    .bind(&c.snapshot)
    .bind(c.expires_at)
    .bind(c.signature)
    .bind(c.key_id)
    .bind(c.payload_sha256)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| {
        let err = Error::Db(e);
        if err.is_unique_violation() {
            Error::conflict("证书编号重复，或该公会/持有人已有同类有效证书")
        } else {
            err
        }
    })?;

    upsert_projection(
        conn,
        c.guild_id,
        c.holder_user_id,
        c.kind,
        true,
        c.expires_at,
    )
    .await?;
    push_event(conn, c.id, None, "issued", Some(c.holder_user_id), "签发").await?;
    Ok(row)
}

pub async fn by_id(pool: &PgPool, id: Uuid) -> Result<Option<CertificateRow>> {
    sqlx::query_as::<_, CertificateRow>(
        r#"
        SELECT id, code, kind, template_id, guild_id, holder_user_id, status,
               snapshot, issued_at, expires_at, revoked_at, signature, key_id, payload_sha256
        FROM certificates WHERE id = $1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 按编号查。验真是高频只读路径，走 `code` 的唯一索引。
pub async fn by_code(pool: &PgPool, code: &str) -> Result<Option<CertificateRow>> {
    sqlx::query_as::<_, CertificateRow>(
        r#"
        SELECT id, code, kind, template_id, guild_id, holder_user_id, status,
               snapshot, issued_at, expires_at, revoked_at, signature, key_id, payload_sha256
        FROM certificates WHERE code = $1
        "#,
    )
    .bind(code)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn list_for_guild(pool: &PgPool, guild_id: Uuid) -> Result<Vec<CertificateRow>> {
    sqlx::query_as::<_, CertificateRow>(
        r#"
        SELECT id, code, kind, template_id, guild_id, holder_user_id, status,
               snapshot, issued_at, expires_at, revoked_at, signature, key_id, payload_sha256
        FROM certificates
        WHERE guild_id = $1 AND status = 'issued'
        ORDER BY issued_at DESC
        "#,
    )
    .bind(guild_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

pub async fn list_for_holder(pool: &PgPool, user_id: Uuid) -> Result<Vec<CertificateRow>> {
    sqlx::query_as::<_, CertificateRow>(
        r#"
        SELECT id, code, kind, template_id, guild_id, holder_user_id, status,
               snapshot, issued_at, expires_at, revoked_at, signature, key_id, payload_sha256
        FROM certificates
        WHERE holder_user_id = $1
        ORDER BY issued_at DESC
        "#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 吊销。同时关掉投影并写事件，幂等：重复吊销返回 `Conflict`。
pub async fn revoke(
    conn: &mut PgConnection,
    cert_id: Uuid,
    actor_id: Uuid,
    reason: &str,
) -> Result<()> {
    let row: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
        r#"
        UPDATE certificates
        SET status = 'revoked', revoked_at = now(), revoke_reason = $2, revoked_by = $3
        WHERE id = $1 AND status = 'issued'
        RETURNING guild_id, holder_user_id, kind, status
        "#,
    )
    .bind(cert_id)
    .bind(reason)
    .bind(actor_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;

    let Some((guild_id, holder, kind, status)) = row else {
        return Err(Error::conflict("证书不存在或已不是 issued 状态"));
    };

    upsert_projection(conn, guild_id, holder, &kind, false, None).await?;
    push_event(
        conn,
        cert_id,
        Some("issued"),
        &status,
        Some(actor_id),
        reason,
    )
    .await?;
    Ok(())
}

/// 换发：旧证标记 superseded，新证另起一行。历史不能被改写，
/// 所以是「新增 + 指向」而不是「原地改字段」。
pub async fn supersede(
    conn: &mut PgConnection,
    old_id: Uuid,
    new_id: Uuid,
    actor_id: Uuid,
) -> Result<()> {
    let row: Option<(Uuid, Uuid, String)> = sqlx::query_as(
        r#"
        UPDATE certificates
        SET status = 'superseded', superseded_by = $2
        WHERE id = $1 AND status = 'issued'
        RETURNING guild_id, holder_user_id, kind
        "#,
    )
    .bind(old_id)
    .bind(new_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;

    let Some((guild_id, holder, kind)) = row else {
        return Err(Error::conflict("旧证书不存在或已不是 issued 状态"));
    };
    // 投影指向新证：`expires_at` 由新证的签发流程负责覆盖
    upsert_projection(conn, guild_id, holder, &kind, true, None).await?;
    push_event(
        conn,
        old_id,
        Some("issued"),
        "superseded",
        Some(actor_id),
        "换发",
    )
    .await?;
    Ok(())
}

async fn upsert_projection(
    conn: &mut PgConnection,
    guild_id: Uuid,
    holder: Uuid,
    kind: &str,
    active: bool,
    valid_until: Option<DateTime<Utc>>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO cert_projection (guild_id, holder_user_id, kind, active, valid_until)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (guild_id, holder_user_id, kind)
        DO UPDATE SET active = EXCLUDED.active, valid_until = EXCLUDED.valid_until
        "#,
    )
    .bind(guild_id)
    .bind(holder)
    .bind(kind)
    .bind(active)
    .bind(valid_until)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

async fn push_event(
    conn: &mut PgConnection,
    cert_id: Uuid,
    from: Option<&str>,
    to: &str,
    actor: Option<Uuid>,
    reason: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO certificate_events (cert_id, from_status, to_status, actor_id, reason)
        VALUES ($1, $2, $3, $4, $5)
        "#,
    )
    .bind(cert_id)
    .bind(from)
    .bind(to)
    .bind(actor)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// gate 判定用：某人在某公会持有的有效证书类型。
///
/// 只读投影表，**不回查 certificates**：这条路径在每条写请求上都会跑，
/// 投影表是 `(guild, holder, kind)` 主键，命中一次索引就够。
pub async fn active_kinds(
    pool: &PgPool,
    guild_id: Uuid,
    user_id: Uuid,
) -> Result<Vec<ProjectionRow>> {
    sqlx::query_as::<_, ProjectionRow>(
        r#"
        SELECT kind, active, valid_until
        FROM cert_projection
        WHERE guild_id = $1 AND holder_user_id = $2 AND active = true
        "#,
    )
    .bind(guild_id)
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 验真日志。失败也要记——伪造证书的尝试本身就是风控信号。
pub async fn log_verify(
    pool: &PgPool,
    code: &str,
    ip: Option<&str>,
    ua: Option<&str>,
    result: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO cert_verify_log (code, ip, ua, result)
        VALUES ($1, $2::inet, $3, $4)
        "#,
    )
    .bind(code)
    .bind(ip)
    .bind(ua)
    .bind(result)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 把过期证的投影关掉。由 worker 定时跑；`valid_until` 到期即失效，
/// gate 侧也会按时间判断，所以这里晚跑一会儿不会造成越权，只是让
/// 投影表保持干净。
pub async fn refresh_expired(pool: &PgPool) -> Result<u64> {
    let r = sqlx::query(
        r#"
        UPDATE cert_projection p
        SET active = false
        WHERE p.active = true AND p.valid_until IS NOT NULL AND p.valid_until <= now()
          AND NOT EXISTS (
              SELECT 1 FROM certificates c
              WHERE c.guild_id = p.guild_id
                AND c.holder_user_id = p.holder_user_id
                AND c.kind = p.kind
                AND c.status = 'issued'
                AND (c.expires_at IS NULL OR c.expires_at > now())
          )
        "#,
    )
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}
