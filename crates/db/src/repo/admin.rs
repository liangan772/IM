//! 运营后台的查询。
//!
//! 这些查询只服务 `/v1/admin/*`，与业务仓储分开的理由不是「目录好看」，
//! 而是**它们的读放大完全不同**：业务查询都带 `channel_id = $1` 这类高
//! 选择性条件，后台查询天然要全表聚合、模糊检索、跨表 JOIN。混在一起
//! 早晚会有人在业务路径上复用一条后台查询，然后 P99 莫名其妙变差。
//!
//! # 分页口径
//!
//! 列表接口一律 `LIMIT/OFFSET`，并**单独查一次总数**。用窗口函数
//! `count(*) OVER ()` 能省一次往返，但空结果时拿不到总数——后台的分页器
//! 会显示成 0 条，比多一次查询更糟。

use serde_json::Value as Json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{
    AdminAuditRow, AdminChannelRow, AdminPostRow, AdminUserRow, HourlyPoint, OverviewCounts,
};

/// 概览聚合。`hours` 是「最近多少小时」的口径，由调用方决定（默认 24）。
///
/// 所有计数都是精确的 `count(*)`。表大到这个查询变慢时应当改成
/// `pg_class.reltuples` 估算 + 定时快照，而不是加缓存——加缓存只会让
/// 「刚才封的人怎么还在列表里」这种问题更难查。
pub async fn overview(pool: &PgPool, hours: i32) -> Result<OverviewCounts> {
    sqlx::query_as::<_, OverviewCounts>(
        r#"
        SELECT
          (SELECT count(*) FROM users WHERE deleted_at IS NULL)                     AS users,
          (SELECT count(*) FROM users WHERE deleted_at IS NULL AND status = 'active') AS users_active,
          (SELECT count(*) FROM users WHERE created_at > now() - make_interval(hours => $1)) AS users_new,
          (SELECT count(*) FROM channels WHERE deleted_at IS NULL)                  AS channels,
          (SELECT count(*) FROM messages WHERE deleted_at IS NULL)                  AS messages,
          (SELECT count(*) FROM messages WHERE created_at > now() - make_interval(hours => $1)) AS messages_new,
          (SELECT count(*) FROM posts WHERE deleted_at IS NULL)                     AS posts,
          (SELECT count(*) FROM posts WHERE created_at > now() - make_interval(hours => $1)) AS posts_new,
          (SELECT count(*) FROM guilds WHERE deleted_at IS NULL)                    AS guilds,
          (SELECT count(*) FROM certificates WHERE status = 'active')               AS certs_active,
          (SELECT count(*) FROM uploads
            WHERE status = 'ready' AND confirmed_at > now() - make_interval(hours => $1)) AS uploads_ready,
          (SELECT count(*) FROM risk_decisions
            WHERE decision IN ('Deny','Review')
              AND created_at > now() - make_interval(hours => $1))                  AS decisions_blocked,
          (SELECT count(*) FROM outbox WHERE published_at IS NULL)                  AS outbox_pending,
          (SELECT extract(epoch FROM (now() - min(created_at)))::float8
             FROM outbox WHERE published_at IS NULL)                                AS outbox_oldest_secs
        "#,
    )
    .bind(hours)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)
}

/// 按小时的消息量与注册量。没有数据的桶补 0，否则前端画出来的折线会
/// 在「没人说话的那两个小时」直接跳过，看起来像时间被压缩了。
pub async fn hourly(pool: &PgPool, hours: i32) -> Result<Vec<HourlyPoint>> {
    sqlx::query_as::<_, HourlyPoint>(
        r#"
        WITH buckets AS (
            SELECT generate_series(
                date_trunc('hour', now()) - make_interval(hours => ($1::int - 1)),
                date_trunc('hour', now()),
                interval '1 hour'
            ) AS hour
        )
        SELECT b.hour,
               coalesce(m.n, 0) AS messages,
               coalesce(u.n, 0) AS signups
        FROM buckets b
        LEFT JOIN (
            SELECT date_trunc('hour', created_at) AS h, count(*) AS n
            FROM messages
            WHERE created_at > now() - make_interval(hours => $1) AND deleted_at IS NULL
            GROUP BY 1
        ) m ON m.h = b.hour
        LEFT JOIN (
            SELECT date_trunc('hour', created_at) AS h, count(*) AS n
            FROM users
            WHERE created_at > now() - make_interval(hours => $1)
            GROUP BY 1
        ) u ON u.h = b.hour
        ORDER BY b.hour
        "#,
    )
    .bind(hours)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 用户检索。`q` 同时匹配 handle / email / 昵称——运营通常只知道其中一个。
/// 邮箱是敏感字段，但后台本来就要能看到「这个人注册用的什么邮箱」，
/// 隐藏它只会让人去翻数据库。
pub async fn list_users(
    pool: &PgPool,
    q: Option<&str>,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<AdminUserRow>, i64)> {
    let rows = sqlx::query_as::<_, AdminUserRow>(
        r#"
        SELECT u.id, u.handle, u.email, u.display_name, u.status, u.created_at,
               (SELECT count(*) FROM user_sessions s
                 WHERE s.user_id = u.id AND s.revoked_at IS NULL AND s.expires_at > now()) AS sessions
        FROM users u
        WHERE u.deleted_at IS NULL
          AND ($1::text IS NULL OR u.handle ILIKE '%' || $1 || '%'
               OR u.email ILIKE '%' || $1 || '%'
               OR u.display_name ILIKE '%' || $1 || '%')
          AND ($2::text IS NULL OR u.status = $2)
        ORDER BY u.created_at DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(q)
    .bind(status)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    let total: (i64,) = sqlx::query_as(
        r#"
        SELECT count(*) FROM users u
        WHERE u.deleted_at IS NULL
          AND ($1::text IS NULL OR u.handle ILIKE '%' || $1 || '%'
               OR u.email ILIKE '%' || $1 || '%'
               OR u.display_name ILIKE '%' || $1 || '%')
          AND ($2::text IS NULL OR u.status = $2)
        "#,
    )
    .bind(q)
    .bind(status)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;

    Ok((rows, total.0))
}

/// 改账号状态。返回受影响行数：0 表示用户不存在或已注销，调用方应当
/// 返回 404 而不是「成功」。
pub async fn set_user_status(conn: &mut PgConnection, id: Uuid, status: &str) -> Result<u64> {
    let r = sqlx::query(
        "UPDATE users SET status = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(status)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

/// 吊销某人的全部 refresh 会话。封号必须做这一步：访问令牌 15 分钟内
/// 仍可用是已知取舍，但**不能让他在 15 分钟后靠 refresh 自动复活**。
pub async fn revoke_sessions(conn: &mut PgConnection, user_id: Uuid) -> Result<u64> {
    let r = sqlx::query(
        "UPDATE user_sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

pub async fn list_channels(
    pool: &PgPool,
    q: Option<&str>,
    include_archived: bool,
    limit: i64,
    offset: i64,
) -> Result<(Vec<AdminChannelRow>, i64)> {
    let rows = sqlx::query_as::<_, AdminChannelRow>(
        r#"
        SELECT c.id, c.guild_id, g.name AS guild_name, c.kind, c.name, c.topic,
               c.is_private, c.last_seq,
               (SELECT count(*) FROM channel_members m WHERE m.channel_id = c.id) AS members,
               (SELECT count(*) FROM messages m
                 WHERE m.channel_id = c.id AND m.deleted_at IS NULL)             AS messages,
               c.created_at, c.deleted_at
        FROM channels c
        LEFT JOIN guilds g ON g.id = c.guild_id
        WHERE ($1::bool OR c.deleted_at IS NULL)
          AND ($2::text IS NULL OR c.name ILIKE '%' || $2 || '%'
               OR g.name ILIKE '%' || $2 || '%')
        ORDER BY c.created_at DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(include_archived)
    .bind(q)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    let total: (i64,) = sqlx::query_as(
        r#"
        SELECT count(*) FROM channels c
        LEFT JOIN guilds g ON g.id = c.guild_id
        WHERE ($1::bool OR c.deleted_at IS NULL)
          AND ($2::text IS NULL OR c.name ILIKE '%' || $2 || '%'
               OR g.name ILIKE '%' || $2 || '%')
        "#,
    )
    .bind(include_archived)
    .bind(q)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;

    Ok((rows, total.0))
}

/// 归档 = 软删。频道行保留，消息保留，只是不再出现在任何列表里。
/// 真正的物理删除留给独立的数据保留任务——后台点一下就把几万条消息
/// 抹掉，没有后悔的余地。
pub async fn set_channel_archived(
    conn: &mut PgConnection,
    id: Uuid,
    archived: bool,
) -> Result<u64> {
    let r = if archived {
        sqlx::query("UPDATE channels SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .execute(&mut *conn)
            .await
    } else {
        sqlx::query(
            "UPDATE channels SET deleted_at = NULL WHERE id = $1 AND deleted_at IS NOT NULL",
        )
        .bind(id)
        .execute(&mut *conn)
        .await
    }
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

pub async fn list_posts(
    pool: &PgPool,
    status: Option<&str>,
    q: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<AdminPostRow>, i64)> {
    let rows = sqlx::query_as::<_, AdminPostRow>(
        r#"
        SELECT p.id, p.community_id, cm.name AS community_name,
               p.author_id, u.handle AS author_handle,
               p.title, p.status, p.like_count, p.comment_count, p.created_at
        FROM posts p
        LEFT JOIN communities cm ON cm.id = p.community_id
        LEFT JOIN users u ON u.id = p.author_id
        WHERE p.deleted_at IS NULL
          AND ($1::text IS NULL OR p.status = $1)
          AND ($2::text IS NULL OR p.title ILIKE '%' || $2 || '%')
        ORDER BY p.created_at DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(status)
    .bind(q)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    let total: (i64,) = sqlx::query_as(
        r#"
        SELECT count(*) FROM posts p
        WHERE p.deleted_at IS NULL
          AND ($1::text IS NULL OR p.status = $1)
          AND ($2::text IS NULL OR p.title ILIKE '%' || $2 || '%')
        "#,
    )
    .bind(status)
    .bind(q)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;

    Ok((rows, total.0))
}

pub async fn set_post_status(conn: &mut PgConnection, id: Uuid, status: &str) -> Result<u64> {
    let r = sqlx::query("UPDATE posts SET status = $2 WHERE id = $1 AND deleted_at IS NULL")
        .bind(id)
        .bind(status)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

pub struct NewAudit<'a> {
    pub actor_id: Uuid,
    pub action: &'a str,
    pub target_type: &'a str,
    pub target_id: Option<&'a str>,
    pub detail: &'a Json,
    pub ip: Option<&'a str>,
}

pub async fn audit(conn: &mut PgConnection, a: NewAudit<'_>) -> Result<i64> {
    let r: (i64,) = sqlx::query_as(
        r#"
        INSERT INTO admin_audit_log (actor_id, action, target_type, target_id, detail, ip)
        VALUES ($1, $2, $3, $4, $5, $6::inet)
        RETURNING id
        "#,
    )
    .bind(a.actor_id)
    .bind(a.action)
    .bind(a.target_type)
    .bind(a.target_id)
    .bind(a.detail)
    .bind(a.ip)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.0)
}

pub async fn list_audit(pool: &PgPool, limit: i64, offset: i64) -> Result<Vec<AdminAuditRow>> {
    sqlx::query_as::<_, AdminAuditRow>(
        r#"
        SELECT a.id, a.actor_id, u.handle AS actor_handle, a.action,
               a.target_type, a.target_id, a.detail, a.ip::text AS ip, a.created_at
        FROM admin_audit_log a
        LEFT JOIN users u ON u.id = a.actor_id
        ORDER BY a.id DESC
        LIMIT $1 OFFSET $2
        "#,
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}
