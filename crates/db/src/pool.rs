//! 连接池与迁移。
//!
//! 池大小的公式：`总连接数 ≤ Postgres max_connections × 0.8`。留下来的 20%
//! 给迁移、备份、人工排障。三个进程（api / gateway / worker）共用这个上限的
//! 分配，所以每个进程的 `IM_POOL_MAX` 应该是 `总上限 / 进程数`，不是都取满。
//!
//! 一个反直觉但必须坚持的点：**池子不能配太小**。`acquire_timeout` 到点会
//! 返回 `PoolTimedOut`，请求直接 500；而池子配得刚好够用，会在流量尖峰时
//! 出现大面积超时。宁可让请求在池上排队，也不要让它一进来就失败——队列
//! 有 `acquire_timeout` 兜底，失败却没有任何缓冲。

use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};

use im_shared::{Error, Result};

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    pub async fn connect(url: &str, max_conns: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_conns.max(2))
            // 池里排队最多等 5 秒。超过就说明下游已经病态，快速失败比拖死上游好
            .acquire_timeout(Duration::from_secs(5))
            // 空闲连接保留 10 分钟，太短会频繁重建（每次重建都要走 TCP+认证）
            .idle_timeout(Some(Duration::from_secs(600)))
            .max_lifetime(Some(Duration::from_secs(1800)))
            .test_before_acquire(false)
            .connect(url)
            .await
            .map_err(Error::Db)?;

        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 跑迁移。生产环境建议由独立的迁移任务执行（`IM_RUN_MIGRATIONS=0`），
    /// 避免三个进程同时启动时互相抢 advisory lock。
    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("../../migrations")
            .run(&self.pool)
            .await
            .map_err(|e| Error::Internal(format!("迁移失败：{e}")))?;
        Ok(())
    }

    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(Error::Db)?;
        Ok(())
    }

    /// 池的实时水位，健康检查接口用。`in_use == max` 说明已经在饱和点。
    pub fn saturation(&self) -> (u32, u32) {
        (self.pool.size(), self.pool.num_idle() as u32)
    }
}
