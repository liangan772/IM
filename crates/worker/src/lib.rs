//! 后台任务进程：outbox 投递 + 定时维护。
//!
//! 为什么单独一个进程而不是塞进 api：
//! * api 重启时投递不能中断，否则用户会看到「消息发出去了但对方没收到」；
//! * 投递任务会长时间占着一个数据库连接做批量认领，和 HTTP 请求抢池子
//!   不划算；
//! * 出故障时可以单独重启 worker，不用把整条写路径一起停掉。

pub mod maintenance;
pub mod outbox;

use anyhow::Context;

use im_cache::Cache;
use im_db::Db;

pub async fn run() -> anyhow::Result<()> {
    let cfg = im_shared::Config::from_env();

    let db = Db::connect(&cfg.database_url, cfg.pool_max)
        .await
        .map_err(|e| anyhow::anyhow!("连接数据库失败：{e}"))?;
    db.ping().await.context("数据库不可用")?;

    let cache = Cache::connect(cfg.redis_url.as_deref(), cfg.redis_cluster)
        .await
        .map_err(|e| anyhow::anyhow!("连接缓存失败：{e}"))?;

    if cache.is_memory() {
        anyhow::bail!(
            "worker 必须连接真实 Redis：进程内内存后端只在本进程内可见，\
             投递出去的广播没有任何消费者。请配置 REDIS_URL。"
        );
    }

    let node_id =
        std::env::var("IM_NODE_ID").unwrap_or_else(|_| format!("worker-{}", std::process::id()));

    maintenance::spawn_all(db.clone());

    let pump = outbox::OutboxPump::new(db, cache, node_id);
    tokio::select! {
        _ = pump.run() => {
            tracing::error!("outbox 投递任务意外退出");
        }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("收到退出信号，worker 停止");
        }
    }
    Ok(())
}
