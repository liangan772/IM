//! 消息追加与读取。
//!
//! # 一次写消息到底做了什么
//!
//! ```text
//! BEGIN
//!   UPDATE channels SET last_seq = last_seq + 1 RETURNING last_seq   -- 取号
//!   INSERT INTO messages (...)                                       -- 业务真相
//!   INSERT INTO message_mentions (...)                               -- 提及
//!   INSERT INTO outbox (...)                                         -- 待投递事件
//!   INSERT INTO risk_decisions (...)                                 -- 风控留痕
//! COMMIT
//! ```
//!
//! 全部在一个事务里。任何一步失败都整体回滚——包括已经自增的 `last_seq`
//! （PG 的行锁回滚会还原），所以 seq 不会因为失败而跳号。
//!
//! 投递是 worker 从 outbox 拉出来做的，**不在这个事务里**。这样即使 WS
//! 网关全挂，消息也已经落库，重启后补齐；反过来，如果在这里就投递，事务
//! 还没提交就可能把消息推给客户端，客户端回头查库查不到。

use chrono::{DateTime, Utc};
use serde_json::{json, Value as Json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::MessageRow;

pub struct NewMessage<'a> {
    pub channel_id: Uuid,
    pub sender_id: Uuid,
    pub kind: &'a str,
    pub content: Json,
    pub reply_to: Option<i64>,
    pub client_msg_id: Uuid,
    pub mentions: &'a [Uuid],
}

#[derive(Debug, Clone)]
pub struct Appended {
    pub id: i64,
    pub seq: i64,
    pub created_at: DateTime<Utc>,
}

/// 追加一条消息。`conn` 必须是调用方已经开好的事务——本函数不自己 `begin`，
/// 因为调用方可能还要在同一个事务里写风控判决。
pub async fn append(conn: &mut PgConnection, m: NewMessage<'_>) -> Result<Appended> {
    // 1) 取号。单行 UPDATE，锁只覆盖这一条 UPDATE 语句的持续时间
    let seq = super::channels::bump_seq(&mut *conn, m.channel_id).await?;

    // 2) 写消息
    let row = sqlx::query_as::<_, (i64, i64, DateTime<Utc>)>(
        r#"
        INSERT INTO messages (channel_id, seq, sender_id, kind, content, reply_to, client_msg_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        RETURNING id, seq, created_at
        "#,
    )
    .bind(m.channel_id)
    .bind(seq)
    .bind(m.sender_id)
    .bind(m.kind)
    .bind(&m.content)
    .bind(m.reply_to)
    .bind(m.client_msg_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| {
        let err = Error::Db(e);
        // (channel_id, client_msg_id) 唯一：客户端重试同一个 Idempotency-Key
        if err.is_unique_violation() {
            Error::conflict("client_msg_id 重复，属于重试请求")
        } else {
            err
        }
    })?;

    // 3) 提及
    if !m.mentions.is_empty() {
        sqlx::query(
            r#"
            INSERT INTO message_mentions (message_id, user_id)
            SELECT $1, unnest($2::uuid[])
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(row.0)
        .bind(m.mentions)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    }

    // 4) outbox。载荷是自包含的：worker 不需要再回查业务表，
    //    也就不会出现「事件写下了、但业务行已被改」的读取不一致。
    let payload = json!({
        "type": "message.created",
        "message_id": row.0,
        "channel_id": m.channel_id,
        "seq": row.1,
        "sender_id": m.sender_id,
        "kind": m.kind,
        "content": m.content,
        "reply_to": m.reply_to,
        "mentions": m.mentions,
        "created_at": row.2.timestamp_millis(),
    });
    super::outbox::enqueue(conn, "channel", m.channel_id, "message.created", &payload).await?;

    Ok(Appended {
        id: row.0,
        seq: row.1,
        created_at: row.2,
    })
}

/// 一条风控判决的落库参数。
///
/// 用结构体而不是十一个位置参数：这十一项里有六个是字符串，位置传错
/// 编译器不会报错，只会在某个管理后台页面上显示成「同一个字段的两份
/// 副本」。字段名在这里是文档，也是防线。
pub struct DecisionRecord<'a> {
    pub trace_id: Uuid,
    pub subject_type: &'a str,
    pub subject_id: Option<Uuid>,
    pub action: &'a str,
    pub facts: &'a Json,
    pub hits: &'a Json,
    pub score: i32,
    pub decision: &'a str,
    pub ruleset_version: i64,
    pub latency_us: i32,
}

/// 写风控判决。可以和 `append` 在同一个事务里调，保证「消息存在」与
/// 「判决存在」同时成立或同时不存在。
pub async fn record_decision(conn: &mut PgConnection, r: DecisionRecord<'_>) -> Result<i64> {
    let row: (i64,) = sqlx::query_as(
        r#"
        INSERT INTO risk_decisions
            (trace_id, subject_type, subject_id, action, facts, hits,
             score, decision, ruleset_version, latency_us)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
        RETURNING id
        "#,
    )
    .bind(r.trace_id)
    .bind(r.subject_type)
    .bind(r.subject_id)
    .bind(r.action)
    .bind(r.facts)
    .bind(r.hits)
    .bind(r.score)
    .bind(r.decision)
    .bind(r.ruleset_version)
    .bind(r.latency_us)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(row.0)
}

/// 按 client_msg_id 找回已存在的消息（幂等重试路径）。
pub async fn by_client_id(
    pool: &PgPool,
    channel_id: Uuid,
    client_msg_id: Uuid,
) -> Result<Option<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages
        WHERE channel_id = $1 AND client_msg_id = $2
        "#,
    )
    .bind(channel_id)
    .bind(client_msg_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 游标分页：取 `seq > after_seq` 的最多 `limit` 条，按 seq 升序。
///
/// 用游标不用 OFFSET：`OFFSET 100000` 会扫过 10 万行再丢掉，而
/// `seq > ?` 直接走索引 seek。
pub async fn list_after(
    pool: &PgPool,
    channel_id: Uuid,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages
        WHERE channel_id = $1 AND seq > $2 AND deleted_at IS NULL
        ORDER BY seq ASC
        LIMIT $3
        "#,
    )
    .bind(channel_id)
    .bind(after_seq)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 反方向分页：取 `seq < before_seq` 的最多 `limit` 条，**结果按 seq 升序返回**。
/// 给「往上翻历史」用。
pub async fn list_before(
    pool: &PgPool,
    channel_id: Uuid,
    before_seq: i64,
    limit: i64,
) -> Result<Vec<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT * FROM (
            SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
                   client_msg_id, created_at, edited_at, deleted_at
            FROM messages
            WHERE channel_id = $1 AND seq < $2 AND deleted_at IS NULL
            ORDER BY seq DESC
            LIMIT $3
        ) t ORDER BY seq ASC
        "#,
    )
    .bind(channel_id)
    .bind(before_seq)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 频道内子串搜索。
///
/// # 为什么是 ILIKE 而不是全文检索
///
/// 中文没有词边界，`to_tsvector` 的默认解析器对中文几乎不起作用，
/// 装了中文分词扩展才能用。子串匹配对 CJK 反而更符合直觉：搜「部署」
/// 能命中「部署方案」，也命中「一键部署脚本」。
///
/// 代价是**没有索引可用**，全表扫频道内的行。所以这里硬性限制 50 条、
/// 并且必须带 `channel_id` 过滤（走 `(channel_id, seq)` 索引先把范围
/// 收窄到一个频道）。数据量到千万级时需要换成 pg_trgm 或外部检索，
/// 届时**只换这一条 SQL**，接口形状不变。
///
/// # 通配符转义
///
/// 用户输入的 `%` 和 `_` 在 LIKE 里是通配符。不转义的话，搜 `%` 会命中
/// 全部消息——看起来像「搜索坏了」，实际是注入了一个通配符。用 `~` 做
/// 转义符（而不是反斜杠）：PG 的字符串字面量里反斜杠本身还要再转义一层，
/// `~` 在正文里少见到可以忽略冲突。
pub async fn search(
    pool: &PgPool,
    channel_id: Uuid,
    q: &str,
    limit: i64,
) -> Result<Vec<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages
        WHERE channel_id = $1
          AND deleted_at IS NULL
          AND content->>'text' ILIKE '%' || $2 || '%' ESCAPE '~'
        ORDER BY seq DESC
        LIMIT $3
        "#,
    )
    .bind(channel_id)
    .bind(like_escape(q))
    .bind(limit.clamp(1, 50))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 转义 LIKE 通配符。`~` 是 ESCAPE 子句指定的转义符。
pub fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c == '~' || c == '%' || c == '_' {
            out.push('~');
        }
        out.push(c);
    }
    out
}

pub async fn by_id(pool: &PgPool, id: i64) -> Result<Option<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages WHERE id = $1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 按 (channel_id, seq) 取一条。seq 是客户端唯一持有的定位信息，
/// 所以编辑、删除、引用都走这个入口，而不是让客户端拿内部 `id`。
pub async fn by_seq(pool: &PgPool, channel_id: Uuid, seq: i64) -> Result<Option<MessageRow>> {
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages WHERE channel_id = $1 AND seq = $2
        "#,
    )
    .bind(channel_id)
    .bind(seq)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 编辑正文。**只允许作者本人、只允许 text 类型、只允许未删除**。
///
/// 三条限制都写进 `WHERE` 而不是先查后改：先查后改在并发下会给出
/// 「检查通过、写入越权」的窗口。`rows_affected == 0` 就把三种情况
/// 统一报成 NotFound——对客户端来说它们都是「这条改不了」。
pub async fn edit(
    conn: &mut PgConnection,
    channel_id: Uuid,
    seq: i64,
    sender_id: Uuid,
    content: &Json,
) -> Result<()> {
    let row: Option<(i64, DateTime<Utc>)> = sqlx::query_as(
        r#"
        UPDATE messages
        SET content = $3, edited_at = now()
        WHERE channel_id = $1 AND seq = $2 AND sender_id = $4
          AND deleted_at IS NULL AND kind = 'text'
        RETURNING id, edited_at
        "#,
    )
    .bind(channel_id)
    .bind(seq)
    .bind(content)
    .bind(sender_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;

    let Some((id, edited_at)) = row else {
        return Err(Error::NotFound);
    };

    let payload = json!({
        "type": "message.updated",
        "message_id": id,
        "channel_id": channel_id,
        "seq": seq,
        "content": content,
        "edited_at": edited_at.timestamp_millis(),
    });
    super::outbox::enqueue(
        &mut *conn,
        "channel",
        channel_id,
        "message.updated",
        &payload,
    )
    .await?;
    Ok(())
}

/// 软删除。权限判断在 api 层（作者本人或 MANAGE_MESSAGES）。
///
/// 删除也必须发事件：客户端手里已经有这条消息，不发事件的话它会一直
/// 显示在界面上，直到下次重进频道。行本身保留，是为了让审计和
/// 「这条被谁删了」可查。
pub async fn soft_delete(conn: &mut PgConnection, channel_id: Uuid, seq: i64) -> Result<i64> {
    let row: Option<(i64,)> = sqlx::query_as(
        r#"
        UPDATE messages SET deleted_at = now()
        WHERE channel_id = $1 AND seq = $2 AND deleted_at IS NULL
        RETURNING id
        "#,
    )
    .bind(channel_id)
    .bind(seq)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;

    let Some((id,)) = row else {
        return Err(Error::NotFound);
    };

    let payload = json!({
        "type": "message.deleted",
        "message_id": id,
        "channel_id": channel_id,
        "seq": seq,
    });
    super::outbox::enqueue(
        &mut *conn,
        "channel",
        channel_id,
        "message.deleted",
        &payload,
    )
    .await?;
    Ok(id)
}

/// 取一批指定 seq 的消息，用于客户端补洞。
pub async fn list_seqs(pool: &PgPool, channel_id: Uuid, seqs: &[i64]) -> Result<Vec<MessageRow>> {
    if seqs.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, MessageRow>(
        r#"
        SELECT id, channel_id, seq, sender_id, kind, content, reply_to,
               client_msg_id, created_at, edited_at, deleted_at
        FROM messages
        WHERE channel_id = $1 AND seq = ANY($2) AND deleted_at IS NULL
        ORDER BY seq ASC
        "#,
    )
    .bind(channel_id)
    .bind(seqs)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

#[cfg(test)]
mod tests {
    use super::like_escape;

    #[test]
    fn plain_text_is_untouched() {
        assert_eq!(like_escape("部署方案"), "部署方案");
        assert_eq!(like_escape("hello world"), "hello world");
    }

    #[test]
    fn percent_cannot_match_everything() {
        // 不转义的话 `LIKE '%%%'` 会命中所有行，用户会以为搜索坏了
        assert_eq!(like_escape("%"), "~%");
        assert_eq!(like_escape("100%"), "100~%");
    }

    #[test]
    fn underscore_is_literal() {
        // `_` 在 LIKE 里匹配任意单字符
        assert_eq!(like_escape("a_b"), "a~_b");
    }

    #[test]
    fn escape_char_escapes_itself() {
        // 不转义 `~` 的话，用户搜 `~%` 会被解析成「转义符 + 通配符」
        assert_eq!(like_escape("~"), "~~");
        assert_eq!(like_escape("~%"), "~~~%");
    }
}
