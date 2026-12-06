//! 定时维护任务。
//!
//! 这些任务共同的特点：**跑晚了不会造成正确性问题，跑永远不跑才会**。
//! 因此全部设计成「幂等 + 可重入 + 失败只记日志」，任何一个挂掉都不影响
//! 主链路。

use std::time::Duration;

use im_db::{repo, Db};

/// 证书过期：60 秒一次。gate 侧还有时间判断兜底，所以这里允许延迟。
const CERT_TICK: Duration = Duration::from_secs(60);
/// 热度重算：5 分钟一次。热榜本来就是模糊排序，没必要更实时。
const HOT_TICK: Duration = Duration::from_secs(300);
/// 未确认上传的过期清理：1 小时一次。签发记录留着不删只是占一行，
/// 但它会污染「有多少人上传成功」这类统计，所以还是要清。
const UPLOAD_TICK: Duration = Duration::from_secs(3600);
/// 签发记录保留多久。比预签名 URL 的 5 分钟长得多——客户端可能上传成功
/// 却迟迟不确认（用户关了页面），给一天的时间窗口足够宽容。
const UPLOAD_PENDING_HOURS: i32 = 24;

pub fn spawn_all(db: Db) {
    let d1 = db.clone();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(CERT_TICK);
        loop {
            t.tick().await;
            match repo::certs::refresh_expired(d1.pool()).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "已关闭过期证书投影"),
                Err(e) => tracing::error!(error = %e, "刷新证书过期状态失败"),
            }
        }
    });

    // 上传确认的记录清理。跑一次不生成任何可见结果也没关系——它保的是
    // 数据不会无限膨胀，而不是某个功能当下可用。
    let d3 = db.clone();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(UPLOAD_TICK);
        loop {
            t.tick().await;
            match repo::uploads::expire_stale(d3.pool(), UPLOAD_PENDING_HOURS).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "已标记过期未确认的上传"),
                Err(e) => tracing::error!(error = %e, "清理未确认上传失败"),
            }
        }
    });

    let d2 = db;
    tokio::spawn(async move {
        let mut t = tokio::time::interval(HOT_TICK);
        loop {
            t.tick().await;
            let communities = match repo::posts::recent_communities(d2.pool(), 72).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(error = %e, "读取活跃社区失败");
                    continue;
                }
            };
            for cid in communities {
                match repo::posts::recompute_hot(d2.pool(), cid, 72).await {
                    Ok(n) => tracing::debug!(community = %cid, posts = n, "热度已重算"),
                    Err(e) => tracing::error!(error = %e, community = %cid, "热度重算失败"),
                }
            }
        }
    });
}
