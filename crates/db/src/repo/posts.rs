//! 社区：帖子、评论、点赞、热榜。
//!
//! 热度分数由 `im_core::score::hot_score` 计算，落库到 `posts.hot_score`。
//! 之所以存下来而不是查询时算：热榜要 `ORDER BY hot_score DESC` 走索引，
//! 算在 SQL 里会让索引失效，一次查询退化成全表扫描 + 排序。
//!
//! 代价是分数会「过时」。所以 worker 定时批量重算最近 N 小时的帖子，
//! 而不是每次读都算。

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{CommentRow, PostRow};

pub struct NewPost<'a> {
    pub id: Uuid,
    pub community_id: Uuid,
    pub author_id: Uuid,
    pub title: &'a str,
    pub body_md: &'a str,
}

pub async fn create(pool: &PgPool, p: NewPost<'_>) -> Result<PostRow> {
    sqlx::query_as::<_, PostRow>(
        r#"
        INSERT INTO posts (id, community_id, author_id, title, body_md)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING id, community_id, author_id, title, body_md, status,
                  like_count, comment_count, hot_score, pinned, created_at
        "#,
    )
    .bind(p.id)
    .bind(p.community_id)
    .bind(p.author_id)
    .bind(p.title)
    .bind(p.body_md)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)
}

pub async fn by_id(pool: &PgPool, id: Uuid) -> Result<Option<PostRow>> {
    sqlx::query_as::<_, PostRow>(
        r#"
        SELECT id, community_id, author_id, title, body_md, status,
               like_count, comment_count, hot_score, pinned, created_at
        FROM posts WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 时间线。游标是 `(created_at, id)`：单用 created_at 会在同一毫秒的多条
/// 帖子之间出现翻页重复或漏项，所以带上 id 做二级排序。
pub async fn feed(
    pool: &PgPool,
    community_id: Uuid,
    before: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> Result<Vec<PostRow>> {
    let limit = limit.clamp(1, 100);
    match before {
        None => sqlx::query_as::<_, PostRow>(
            r#"
            SELECT id, community_id, author_id, title, body_md, status,
                   like_count, comment_count, hot_score, pinned, created_at
            FROM posts
            WHERE community_id = $1 AND status = 'published' AND deleted_at IS NULL
            ORDER BY created_at DESC, id DESC
            LIMIT $2
            "#,
        )
        .bind(community_id)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(Error::Db),

        Some((ts, id)) => sqlx::query_as::<_, PostRow>(
            r#"
            SELECT id, community_id, author_id, title, body_md, status,
                   like_count, comment_count, hot_score, pinned, created_at
            FROM posts
            WHERE community_id = $1 AND status = 'published' AND deleted_at IS NULL
              AND (created_at, id) < ($2, $3)
            ORDER BY created_at DESC, id DESC
            LIMIT $4
            "#,
        )
        .bind(community_id)
        .bind(ts)
        .bind(id)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(Error::Db),
    }
}

/// 热榜。置顶帖始终在最前。
pub async fn hot(pool: &PgPool, community_id: Uuid, limit: i64) -> Result<Vec<PostRow>> {
    sqlx::query_as::<_, PostRow>(
        r#"
        SELECT id, community_id, author_id, title, body_md, status,
               like_count, comment_count, hot_score, pinned, created_at
        FROM posts
        WHERE community_id = $1 AND status = 'published' AND deleted_at IS NULL
        ORDER BY pinned DESC, hot_score DESC, created_at DESC
        LIMIT $2
        "#,
    )
    .bind(community_id)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 全文检索。走 `posts_search_idx`（`to_tsvector('simple', ...)` 的 GIN 索引）。
/// 用 `simple` 而不是 `english`：内容以中文为主，`english` 的词干化对中文
/// 无效，还会把英文数字切错；`simple` 至少能保证英文关键词精确匹配。
pub async fn search(
    pool: &PgPool,
    community_id: Uuid,
    query: &str,
    limit: i64,
) -> Result<Vec<PostRow>> {
    sqlx::query_as::<_, PostRow>(
        r#"
        SELECT id, community_id, author_id, title, body_md, status,
               like_count, comment_count, hot_score, pinned, created_at
        FROM posts
        WHERE community_id = $1 AND status = 'published' AND deleted_at IS NULL
          AND to_tsvector('simple', title || ' ' || body_md) @@ plainto_tsquery('simple', $2)
        ORDER BY created_at DESC
        LIMIT $3
        "#,
    )
    .bind(community_id)
    .bind(query)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 点赞。`reactions` 的主键保证幂等；只有真正插入成功才加计数，
/// 所以重复点击不会把 like_count 刷上去。
pub async fn like(conn: &mut PgConnection, post_id: Uuid, user_id: Uuid) -> Result<bool> {
    let r = sqlx::query(
        r#"
        INSERT INTO reactions (target_type, target_id, user_id, kind)
        VALUES ('post', $1, $2, 'like')
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(post_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE posts SET like_count = like_count + 1 WHERE id = $1")
        .bind(post_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    Ok(true)
}

pub async fn unlike(conn: &mut PgConnection, post_id: Uuid, user_id: Uuid) -> Result<bool> {
    let r = sqlx::query(
        "DELETE FROM reactions WHERE target_type = 'post' AND target_id = $1
         AND user_id = $2 AND kind = 'like'",
    )
    .bind(post_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Ok(false);
    }
    // GREATEST 防止计数被减成负数
    sqlx::query("UPDATE posts SET like_count = GREATEST(like_count - 1, 0) WHERE id = $1")
        .bind(post_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    Ok(true)
}

pub struct NewComment<'a> {
    pub id: Uuid,
    pub post_id: Uuid,
    pub author_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub body_md: &'a str,
}

/// 发评论。`path` 是物化路径（`/a/b/c`），用一次查询取整棵子树，
/// 不用递归 CTE——递归 CTE 在深楼里会退化成 N 次索引扫描。
pub async fn create_comment(conn: &mut PgConnection, c: NewComment<'_>) -> Result<CommentRow> {
    let parent_path: Option<String> = match c.parent_id {
        None => None,
        Some(pid) => {
            let r: Option<(String,)> = sqlx::query_as("SELECT path FROM comments WHERE id = $1")
                .bind(pid)
                .fetch_optional(&mut *conn)
                .await
                .map_err(Error::Db)?;
            match r {
                Some((p,)) => Some(p),
                None => return Err(Error::invalid("父评论不存在")),
            }
        }
    };

    let path = format!("{}/{}", parent_path.unwrap_or_default(), c.id);

    let row = sqlx::query_as::<_, CommentRow>(
        r#"
        INSERT INTO comments (id, post_id, author_id, parent_id, path, body_md)
        VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING id, post_id, author_id, parent_id, path, body_md, like_count, created_at
        "#,
    )
    .bind(c.id)
    .bind(c.post_id)
    .bind(c.author_id)
    .bind(c.parent_id)
    .bind(&path)
    .bind(c.body_md)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)?;

    sqlx::query("UPDATE posts SET comment_count = comment_count + 1 WHERE id = $1")
        .bind(c.post_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;

    Ok(row)
}

pub async fn comments_of(pool: &PgPool, post_id: Uuid, limit: i64) -> Result<Vec<CommentRow>> {
    sqlx::query_as::<_, CommentRow>(
        r#"
        SELECT id, post_id, author_id, parent_id, path, body_md, like_count, created_at
        FROM comments
        WHERE post_id = $1 AND deleted_at IS NULL
        ORDER BY path ASC
        LIMIT $2
        "#,
    )
    .bind(post_id)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 重算一批帖子的热度。worker 定时调用。
///
/// `hours_back` 之外的帖子热度已经衰减到接近 0，不再重算——否则每次都要
/// 扫全表，而结果几乎不变。
pub async fn recompute_hot(pool: &PgPool, community_id: Uuid, hours_back: i32) -> Result<u64> {
    let rows: Vec<(Uuid, i32, i32, DateTime<Utc>)> = sqlx::query_as(
        r#"
        SELECT id, like_count, comment_count, created_at
        FROM posts
        WHERE community_id = $1
          AND status = 'published'
          AND deleted_at IS NULL
          AND created_at > now() - ($2 || ' hours')::interval
        "#,
    )
    .bind(community_id)
    .bind(hours_back.max(1))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    let now = Utc::now();
    let mut n = 0u64;
    for (id, likes, comments, created) in rows {
        let s = im_core::score::hot_score(likes as i64, comments as i64, created, now);
        sqlx::query("UPDATE posts SET hot_score = $2 WHERE id = $1")
            .bind(id)
            .bind(s)
            .execute(pool)
            .await
            .map_err(Error::Db)?;
        n += 1;
    }
    Ok(n)
}

pub async fn set_status(pool: &PgPool, post_id: Uuid, status: &str) -> Result<()> {
    let r = sqlx::query("UPDATE posts SET status = $2 WHERE id = $1 AND deleted_at IS NULL")
        .bind(post_id)
        .bind(status)
        .execute(pool)
        .await
        .map_err(Error::Db)?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// 社区是否存在。发帖前唯一必须校验的东西——`posts.community_id` 的外键
/// 也能兜住，但那条报错是 `foreign_key_violation`，对客户端不友好。
pub async fn community_exists(pool: &PgPool, id: Uuid) -> Result<bool> {
    let r: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM communities WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Db)?;
    Ok(r.is_some())
}

/// 建社区。M3 之前只开「一个默认社区」，但接口先留好。
pub async fn create_community(
    pool: &PgPool,
    id: Uuid,
    slug: &str,
    name: &str,
    owner_id: Uuid,
) -> Result<()> {
    sqlx::query("INSERT INTO communities (id, slug, name, owner_id) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(slug)
        .bind(name)
        .bind(owner_id)
        .execute(pool)
        .await
        .map_err(|e| {
            let err = Error::Db(e);
            if err.is_unique_violation() {
                Error::conflict("社区 slug 已被占用")
            } else {
                err
            }
        })?;
    Ok(())
}

/// 最近有发帖的社区 ID。worker 用它缩小热度重算的范围——全表重算是
/// 每 5 分钟扫几十万行，只算活跃社区则通常只有个位数。
pub async fn recent_communities(pool: &PgPool, hours_back: i64) -> Result<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        r#"
        SELECT DISTINCT community_id FROM posts
        WHERE created_at > now() - make_interval(hours => $1)
          AND deleted_at IS NULL
        "#,
    )
    .bind(hours_back.clamp(1, 24 * 30) as i32)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// 社区所有者。删帖权限要用它判定，所以单独一个轻查询，
/// 不要为了一个 uuid 去把整个社区行拉出来。
pub async fn community_owner(pool: &PgPool, community_id: Uuid) -> Result<Option<Uuid>> {
    let r: Option<(Uuid,)> = sqlx::query_as("SELECT owner_id FROM communities WHERE id = $1")
        .bind(community_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Db)?;
    Ok(r.map(|v| v.0))
}

/// 下架。`status` 与 `deleted_at` 一起改：前者管列表可见性（`posts_feed_idx`
/// 是部分索引，只含 published），后者管「这条还在不在」。只改一个的话，
/// 会出现「列表看不到但按 id 还能直接打开」的尴尬状态。
pub async fn take_down(pool: &PgPool, post_id: Uuid) -> Result<()> {
    let r = sqlx::query(
        "UPDATE posts SET status = 'removed', deleted_at = now()
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(post_id)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}
