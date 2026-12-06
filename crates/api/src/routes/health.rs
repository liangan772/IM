//! 健康检查。
//!
//! 分两个端点，因为它们回答的是不同问题：
//! * `/healthz` —— 「进程还活着吗」。**不查任何下游**。查了就会在下游抖动时
//!   把整个集群重启一遍，这是最经典的雪崩放大器。
//! * `/readyz` —— 「能接流量吗」。查 PG 与 Redis，任一不可用就 503，
//!   让负载均衡把本实例摘掉。

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::state::Ctx;

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route("/healthz", get(live))
        .route("/readyz", get(ready))
        .route("/version", get(version))
}

async fn live() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn ready(State(state): State<Ctx>) -> impl IntoResponse {
    let db = state.db.ping().await;
    let cache = state.cache.ping().await;
    let (size, idle) = state.db.saturation();

    let ok = db.is_ok() && cache.is_ok();
    let body = json!({
        "ok": ok,
        "db": db.as_ref().err().map(|e| e.to_string()),
        "cache": cache.as_ref().err().map(|e| e.to_string()),
        "pool": { "size": size, "idle": idle },
        "risk": {
            "degraded": state.risk.is_degraded(),
            "ruleset_version": state.risk.version(),
            "rules": state.risk.snapshot().len(),
        },
        "uptime_secs": state.uptime_secs(),
    });

    let code = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body))
}

async fn version(State(state): State<Ctx>) -> impl IntoResponse {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "name": env!("CARGO_PKG_NAME"),
        "ruleset_version": state.risk.version(),
    }))
}
