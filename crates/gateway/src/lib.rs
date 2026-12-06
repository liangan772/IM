//! WS 网关进程。
//!
//! 只做三件事：认证、订阅、把广播推进连接队列。**不写库、不跑风控、
//! 不解析业务**——这些都在 API 进程里做完了，网关越薄，故障面越小。

pub mod hub;
pub mod ws;

use std::sync::Arc;

use anyhow::Context;
use axum::Router;

use im_cache::Cache;
use im_db::Db;

use hub::Hub;
use ws::GwState;

pub async fn run() -> anyhow::Result<()> {
    let cfg = im_shared::Config::from_env();

    let db = Db::connect(&cfg.database_url, cfg.pool_max)
        .await
        .map_err(|e| anyhow::anyhow!("连接数据库失败：{e}"))?;

    // 网关**不跑迁移**：迁移由 api 或独立任务执行，网关只是消费者。
    // 三个进程同时跑迁移会互相抢 advisory lock，虽然 sqlx 能处理，但没必要。

    let cache = Cache::connect(cfg.redis_url.as_deref(), cfg.redis_cluster)
        .await
        .map_err(|e| anyhow::anyhow!("连接缓存失败：{e}"))?;
    cache
        .ping()
        .await
        .map_err(|e| anyhow::anyhow!("缓存不可用：{e}"))?;

    let broker = cache
        .broker()
        .await
        .map_err(|e| anyhow::anyhow!("初始化广播失败：{e}"))?;

    if cache.is_memory() {
        tracing::warn!(
            "缓存是进程内内存后端：网关将收不到 api 进程发出的广播，\
             只能单进程自娱自乐。多进程部署必须配 REDIS_URL。"
        );
    }

    let hub = Hub::start(&cfg, broker).await;
    tracing::info!(shards = cfg.shards, "网关分片已就绪");

    let listener = tokio::net::TcpListener::bind(&cfg.gateway_bind)
        .await
        .with_context(|| format!("监听 {} 失败", cfg.gateway_bind))?;

    let app: Router = ws::router(GwState {
        cfg: cfg.clone(),
        db,
        hub,
    });

    tracing::info!(bind = %cfg.gateway_bind, "im-gateway 已启动");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
            tracing::info!("收到退出信号");
        })
        .await?;
    Ok(())
}

/// 供测试构造一个不连库的网关状态。
pub async fn test_hub(cfg: &im_shared::Config) -> Arc<Hub> {
    let cache = Cache::connect(None, false).await.expect("内存缓存");
    let broker = cache.broker().await.expect("内存广播");
    Hub::start(cfg, broker).await
}
