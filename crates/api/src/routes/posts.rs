//! 社区发帖与互动。
//!
//! 帖子和消息走的是同一套风控，但事实集不同：帖子有标题、有正文长度、
//! 有外链数，没有「频道」。所以 `scope` 用 `post.create`，规则集里针对
//! 帖子的规则只挂在这个 scope 上。

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use im_cache::keys;
use im_core::risk::Decision;
use im_db::models::PostRow;
use im_db::repo;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::ip::ClientIp;
use crate::risk::{FactBuilder, Rates};
use crate::routes::pagination;
use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/communities/{cid}/posts", get(list_feed).post(create_post))
        .route("/communities/{cid}/posts/hot", get(list_hot))
        .route("/communities/{cid}/posts/search", get(search_posts))
        .route("/communities", post(create_community))
        .route("/posts/{id}", get(get_post).delete(delete_post))
        .route("/posts/{id}/like", post(like_post).delete(unlike_post))
        .route(
            "/posts/{id}/comments",
            get(list_comments).post(create_comment),
        )
}

fn post_dto(p: &PostRow) -> Value {
    json!({
        "id": p.id,
        "community_id": p.community_id,
        "author_id": p.author_id,
        "title": p.title,
        "body_md": p.body_md,
        "status": p.status,
        "like_count": p.like_count,
        "comment_count": p.comment_count,
        "hot_score": p.hot_score,
        "pinned": p.pinned,
        "created_at": p.created_at.timestamp_millis(),
    })
}

#[derive(Deserialize)]
pub struct CreatePostReq {
    pub title: String,
    pub body_md: String,
    pub tags: Option<Vec<String>>,
}

/// 单来源 IP 每小时允许的发帖数。
///
/// 发帖本身要过风控，但风控看的是「这个账号的行为」；批量注册小号刷版
/// 的时候，每个账号都干干净净，只有 IP 维度能看出「同一个来源在灌内容」。
/// 阈值按正常用户远够用来定：正常人一小时发不出 30 篇。
const POST_MAX_PER_IP: u64 = 30;

async fn create_post(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(community_id): Path<Uuid>,
    ip: ClientIp,
    Json(req): Json<CreatePostReq>,
) -> Result<Json<Value>, ApiError> {
    let title = req.title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Err(ApiError::bad_request("标题须为 1–200 字符"));
    }
    if req.body_md.chars().count() > 40_000 {
        return Err(ApiError::bad_request("正文超过 40000 字符"));
    }
    if !repo::posts::community_exists(state.db.pool(), community_id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::not_found("社区不存在"));
    }

    if let Some(ip) = ip.as_str() {
        let n = state
            .cache
            .incr(
                &keys::rate("post_ip", &ip, "1h"),
                Some(std::time::Duration::from_secs(3600)),
            )
            .await
            .ok();
        if n.is_some_and(|n| n > POST_MAX_PER_IP) {
            tracing::warn!(%ip, user = %user.id, "同来源发帖过多，已拒绝");
            return Err(ApiError::too_many("来源地址发帖过于频繁，请稍后再试"));
        }
    }

    // 限流 + 风控。与消息同一套流程，只是 scope 不同。
    let post_1m = state
        .cache
        .incr(
            &keys::rate("post", &user.id.to_string(), "1m"),
            Some(std::time::Duration::from_secs(60)),
        )
        .await
        .ok();

    let db_user = repo::users::get(state.db.pool(), user.id)
        .await
        .map_err(ApiError::from)?;
    let now = Utc::now();

    let mut fb = FactBuilder::new("post.create");
    fb.account(db_user.created_at, now)
        .content(&req.body_md)
        .rates(&Rates {
            post_1m: post_1m.map(|v| v as i64),
            ..Default::default()
        });
    let facts = fb.build();

    let trace_id = Uuid::now_v7();
    let outcome = state.risk.evaluate(&facts, &user.id.to_string());

    if outcome.decision == Decision::Deny {
        let mut tx = state
            .db
            .pool()
            .begin()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
        repo::messages::record_decision(
            &mut tx,
            repo::messages::DecisionRecord {
                trace_id,
                subject_type: "user",
                subject_id: Some(user.id),
                action: "post.create",
                facts: &json!(facts.raw()),
                hits: &im_core::risk::hits_to_json(&outcome.hits),
                score: outcome.score,
                decision: outcome.decision.as_str(),
                ruleset_version: state.risk.version(),
                latency_us: 0,
            },
        )
        .await
        .map_err(ApiError::from)?;
        tx.commit()
            .await
            .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "risk_denied",
            "内容被风控拦截",
            "该内容触发了发布限制，可稍后重试或联系管理员",
        ));
    }

    let post = repo::posts::create(
        state.db.pool(),
        repo::posts::NewPost {
            id: Uuid::now_v7(),
            community_id,
            author_id: user.id,
            title,
            body_md: &req.body_md,
        },
    )
    .await
    .map_err(ApiError::from)?;

    // 新帖立刻算一次热度，避免刚发的帖子在热榜里排序为 0 而沉底
    let _ = repo::posts::recompute_hot(state.db.pool(), community_id, 1).await;

    let fresh = repo::posts::by_id(state.db.pool(), post.id)
        .await
        .map_err(ApiError::from)?
        .unwrap_or(post);

    Ok(Json(post_dto(&fresh)))
}

#[derive(Deserialize)]
pub struct FeedQuery {
    pub before_ts: Option<i64>,
    pub before_id: Option<Uuid>,
    pub limit: Option<i64>,
}

async fn list_feed(
    State(state): State<Ctx>,
    _user: AuthUser,
    Path(community_id): Path<Uuid>,
    Query(q): Query<FeedQuery>,
) -> Result<Json<Value>, ApiError> {
    let before = match (q.before_ts, q.before_id) {
        (Some(ts), Some(id)) => Some((
            DateTime::from_timestamp_millis(ts).unwrap_or_else(Utc::now),
            id,
        )),
        _ => None,
    };
    let limit = pagination(q.limit, 20);
    let rows = repo::posts::feed(state.db.pool(), community_id, before, limit)
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(post_dto).collect();
    Ok(Json(
        json!({ "posts": out, "has_more": out.len() as i64 == limit }),
    ))
}

async fn list_hot(
    State(state): State<Ctx>,
    _user: AuthUser,
    Path(community_id): Path<Uuid>,
    Query(q): Query<crate::routes::channels::LimitOnly>,
) -> Result<Json<Value>, ApiError> {
    let rows = repo::posts::hot(state.db.pool(), community_id, pagination(q.limit, 20))
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(post_dto).collect();
    Ok(Json(json!({ "posts": out })))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// 社区内检索帖子。
///
/// 走 `to_tsvector('simple', ...)` + GIN 索引，不是 `ILIKE`——帖子正文可能
/// 很长，子串匹配要扫全表，而 `simple` 配置至少能命中英文关键词。中文
/// 检索受限于 PG 的默认解析器（没有词边界），这一点在 `repo::posts::search`
/// 的注释里写明了；真要中文分词得装 zhparser，那是部署期决定。
async fn search_posts(
    State(state): State<Ctx>,
    _user: AuthUser,
    Path(community_id): Path<Uuid>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let term = q.q.trim();
    if term.is_empty() {
        return Err(ApiError::bad_request("搜索词不能为空"));
    }
    if term.chars().count() > 128 {
        return Err(ApiError::bad_request("搜索词过长"));
    }

    let rows = repo::posts::search(state.db.pool(), community_id, term, q.limit.unwrap_or(20))
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows.iter().map(post_dto).collect();
    Ok(Json(json!({ "posts": out, "query": term })))
}

#[derive(Deserialize)]
pub struct CreateCommunityReq {
    pub slug: String,
    pub name: String,
}

async fn create_community(
    State(state): State<Ctx>,
    user: AuthUser,
    Json(req): Json<CreateCommunityReq>,
) -> Result<Json<Value>, ApiError> {
    let slug = req.slug.trim().to_lowercase();
    if !(2..=48).contains(&slug.chars().count()) {
        return Err(ApiError::bad_request("slug 长度须为 2–48"));
    }
    let id = Uuid::now_v7();
    repo::posts::create_community(state.db.pool(), id, &slug, req.name.trim(), user.id)
        .await
        .map_err(crate::error::from_db)?;
    Ok(Json(json!({ "id": id, "slug": slug, "name": req.name })))
}

async fn get_post(
    State(state): State<Ctx>,
    _user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let p = repo::posts::by_id(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("帖子不存在"))?;
    Ok(Json(post_dto(&p)))
}

async fn like_post(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    let added = repo::posts::like(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    Ok(Json(json!({ "ok": true, "changed": added })))
}

async fn unlike_post(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    let removed = repo::posts::unlike(&mut tx, id, user.id)
        .await
        .map_err(ApiError::from)?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;
    Ok(Json(json!({ "ok": true, "changed": removed })))
}

#[derive(Deserialize)]
pub struct CreateCommentReq {
    pub body_md: String,
    pub parent_id: Option<Uuid>,
}

async fn create_comment(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(post_id): Path<Uuid>,
    Json(req): Json<CreateCommentReq>,
) -> Result<Json<Value>, ApiError> {
    if req.body_md.trim().is_empty() || req.body_md.chars().count() > 4000 {
        return Err(ApiError::bad_request("评论须为 1–4000 字符"));
    }

    let mut tx = state
        .db
        .pool()
        .begin()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    let c = repo::posts::create_comment(
        &mut tx,
        repo::posts::NewComment {
            id: Uuid::now_v7(),
            post_id,
            author_id: user.id,
            parent_id: req.parent_id,
            body_md: &req.body_md,
        },
    )
    .await
    .map_err(ApiError::from)?;

    tx.commit()
        .await
        .map_err(|e| ApiError::from(im_shared::Error::Db(e)))?;

    Ok(Json(json!({
        "id": c.id,
        "post_id": c.post_id,
        "parent_id": c.parent_id,
        "path": c.path,
        "body_md": c.body_md,
        "created_at": c.created_at.timestamp_millis(),
    })))
}

async fn list_comments(
    State(state): State<Ctx>,
    _user: AuthUser,
    Path(post_id): Path<Uuid>,
    Query(q): Query<crate::routes::channels::LimitOnly>,
) -> Result<Json<Value>, ApiError> {
    let rows = repo::posts::comments_of(state.db.pool(), post_id, pagination(q.limit, 200))
        .await
        .map_err(ApiError::from)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "parent_id": c.parent_id,
                "author_id": c.author_id,
                "path": c.path,
                "body_md": c.body_md,
                "like_count": c.like_count,
                "created_at": c.created_at.timestamp_millis(),
            })
        })
        .collect();
    Ok(Json(json!({ "comments": out })))
}

/// 删帖。作者本人，或社区所有者。
///
/// 这里刻意不查公会权限：社区和公会是两套归属，社区帖子的治理权在
/// 社区所有者手上，把公会角色引进来会让「谁有权删这条」变得说不清。
async fn delete_post(
    State(state): State<Ctx>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let p = repo::posts::by_id(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("帖子不存在"))?;

    let allowed = if p.author_id == Some(user.id) {
        true
    } else {
        repo::posts::community_owner(state.db.pool(), p.community_id)
            .await
            .map_err(ApiError::from)?
            == Some(user.id)
    };
    if !allowed {
        return Err(ApiError::forbidden("只能删除自己的帖子"));
    }

    repo::posts::take_down(state.db.pool(), id)
        .await
        .map_err(ApiError::from)?;

    // 热度是排序用的派生值，下架后必须重算，否则热榜里会留一个
    // 点进去 404 的位置。重算失败不影响删除结果，只记日志。
    if let Err(e) = repo::posts::recompute_hot(state.db.pool(), p.community_id, 72).await {
        tracing::warn!(error = %e, post = %id, "删帖后热度重算失败");
    }

    Ok(Json(json!({ "ok": true, "id": id })))
}
