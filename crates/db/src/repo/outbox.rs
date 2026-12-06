//! Outbox：事务性事件的落盘与认领。
//!
//! 为什么不用「事务提交后直接投递」：提交与投递之间进程崩掉，事件就永久
//! 丢了；反过来先投递再提交，客户端可能收到一条查不到的消息。outbox 把
//! 「写下要发生的事」和「业务数据变更」放进同一个事务，投递变成可重试的
//! 异步动作，代价是**至少一次**投递，客户端必须按 `seq` 去重。
//!
//! 认领用 `FOR UPDATE SKIP LOCKED`：多个 worker 并发拉取时互不阻塞、互不
//! 重复。锁只在事务内有效，所以认领和标记必须在**同一个事务**里：
//!
//! ```ignore
//! let mut tx = pool.begin().await?;
//! let batch = outbox::claim(&mut tx, 100).await?;
//! for row in &batch {
//!     if deliver(row).await.is_ok() {
//!         outbox::mark_published(&mut tx, row.id).await?;
//!     } else {
//!         outbox::bump_attempt(&mut tx, row.id).await?;
//!     }
//! }
//! tx.commit().await?;
//! ```

use serde_json::Value as Json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::OutboxRow;

pub async fn enqueue(
    conn: &mut PgConnection,
    aggregate: &str,
    aggregate_id: Uuid,
    event_type: &str,
    payload: &Json,
) -> Result<i64> {
    let r: (i64,) = sqlx::query_as(
        r#"
        INSERT INTO outbox (aggregate, aggregate_id, event_type, payload)
        VALUES ($1, $2, $3, $4)
        RETURNING id
        "#,
    )
    .bind(aggregate)
    .bind(aggregate_id)
    .bind(event_type)
    .bind(payload)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.0)
}

/// 认领一批待投递事件。必须在事务里调用，锁随事务结束释放。
pub async fn claim(conn: &mut PgConnection, limit: i64) -> Result<Vec<OutboxRow>> {
    sqlx::query_as::<_, OutboxRow>(
        r#"
        SELECT id, aggregate, aggregate_id, event_type, payload, attempts, created_at
        FROM outbox
        WHERE published_at IS NULL
        ORDER BY id ASC
        LIMIT $1
        FOR UPDATE SKIP LOCKED
        "#,
    )
    .bind(limit.clamp(1, 1000))
    .fetch_all(&mut *conn)
    .await
    .map_err(Error::Db)
}

pub async fn mark_published(conn: &mut PgConnection, id: i64) -> Result<()> {
    sqlx::query("UPDATE outbox SET published_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    Ok(())
}

pub async fn bump_attempt(conn: &mut PgConnection, id: i64) -> Result<i32> {
    let r: (i32,) = sqlx::query_as(
        "UPDATE outbox SET attempts = attempts + 1 WHERE id = $1 RETURNING attempts",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.0)
}

/// 超过 `max_attempts` 仍没投出去的事件，视为毒消息：打日志并标记已发布，
/// 避免它永远占着队头把后面的事件堵死。
///
/// 这不是「丢弃」——`outbox` 行还在，`attempts` 也留着，加上 `published_at`
/// 之后可以被离线补偿任务捞回来重放。
pub async fn quarantine(conn: &mut PgConnection, max_attempts: i32) -> Result<u64> {
    let r = sqlx::query(
        r#"
        UPDATE outbox
        SET published_at = now()
        WHERE published_at IS NULL AND attempts >= $1
        "#,
    )
    .bind(max_attempts)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

/// 队列积压深度。worker 用它上报指标；持续增长说明下游堵了。
pub async fn pending_count(pool: &PgPool) -> Result<i64> {
    let r: (i64,) = sqlx::query_as("SELECT count(*) FROM outbox WHERE published_at IS NULL")
        .fetch_one(pool)
        .await
        .map_err(Error::Db)?;
    Ok(r.0)
}

/// 最老一条待投递事件的时间，用于算端到端延迟。
pub async fn oldest_pending(pool: &PgPool) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    let r: Option<(chrono::DateTime<chrono::Utc>,)> =
        sqlx::query_as("SELECT min(created_at) FROM outbox WHERE published_at IS NULL")
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;
    Ok(r.map(|x| x.0))
}
