//! Redis 层。只放**可重建**的数据：限流计数、幂等键、在线租约、热榜、
//! 一次性票据。任何一条数据丢了，都能从 PG 重放出来，不会丢业务真相。
//!
//! `REDIS_URL` 留空时退化成进程内内存后端（`Memory`），用于本机开发和单测。
//!
//! # 单节点与 Cluster 的双栈
//!
//! 两种部署的差别不在 API，而在**一条命令该发给哪个节点**：
//!
//! - 单节点：所有 key 在一个实例上，`ConnectionManager` 一条连接搞定；
//! - Cluster：key 按 slot 分布在多个分片上，发给错误的节点会收到
//!   `MOVED` 重定向。`ClusterConnection` 自己处理这套路由（解析重定向、
//!   维护拓扑、分片故障时重试），所以我们只需要**换成它**，不动一句业务代码。
//!
//! 这就是把「有没有 Cluster」压成两个枚举分支的全部理由：如果为它改动
//! 调用方，那么每个业务模块都会长出一个 `if cluster` 的疙瘩，而它们
//! 本来根本不需要知道这件事。

pub mod broker;
pub mod keys;
pub mod memory;

use std::sync::Arc;
use std::time::Duration;

use redis::aio::ConnectionManager;
use redis::cluster_async::ClusterConnection;
use redis::AsyncCommands;

pub use broker::{Broker, Message, Subscription};
pub use memory::Memory;

use im_shared::{Error, Result};

/// 统一缓存句柄。`Clone` 是廉价的：Redis 侧是连接句柄的 clone
/// （内部共享同一条多路复用连接），内存侧是 `Arc`。
// `Cache` 常驻在 `Arc<AppState>` 里，构造一次用一辈子，clone 次数极少。
// 给它套 Box 只会给每一次调用加一层间接跳转，换不来任何实际收益。
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum Cache {
    Redis(RedisBackend),
    Memory(Arc<Memory>),
}

#[derive(Clone)]
pub struct RedisBackend {
    kind: RedisKind,
    url: String,
    cluster: bool,
}

#[derive(Clone)]
enum RedisKind {
    Single(ConnectionManager),
    Cluster(ClusterConnection),
}

/// 把「同一条命令，两种连接」写成一次。
///
/// 不用 `dyn ConnectionLike`：`redis` 的 `ConnectionLike` 用的是 async fn in
/// trait，不是 dyn-safe 的。宏展开两份静态分发代码，编译期即可内联，
/// 运行期没有任何间接跳转。
macro_rules! with_conn {
    ($kind:expr, |$c:ident| $body:block) => {
        match $kind {
            RedisKind::Single($c) => {
                let mut $c = $c.clone();
                $body
            }
            RedisKind::Cluster($c) => {
                let mut $c = $c.clone();
                $body
            }
        }
    };
}

impl Cache {
    /// 连接。`url` 为 `None` 时使用内存后端；`cluster` 为真时走 Cluster 客户端。
    pub async fn connect(url: Option<&str>, cluster: bool) -> Result<Self> {
        match url {
            None => {
                if cluster {
                    tracing::warn!("IM_REDIS_CLUSTER 已开启但 REDIS_URL 为空，退回内存缓存");
                }
                tracing::warn!("REDIS_URL 未配置，使用进程内内存缓存（仅供开发，不能多实例部署）");
                Ok(Cache::Memory(Arc::new(Memory::new())))
            }
            Some(u) => {
                let kind = if cluster {
                    // Cluster 客户端启动时会做一次拓扑发现；失败就在这里失败，
                    // 而不是等到第一条命令才报错。
                    let client = redis::cluster::ClusterClient::new(vec![u])
                        .map_err(|e| Error::Cache(format!("Redis Cluster 节点列表非法：{e}")))?;
                    let conn = client
                        .get_async_connection()
                        .await
                        .map_err(|e| Error::Cache(format!("Redis Cluster 连接失败：{e}")))?;
                    tracing::info!("Redis 使用 Cluster 模式（命令按 slot 路由）");
                    RedisKind::Cluster(conn)
                } else {
                    let client = redis::Client::open(u)
                        .map_err(|e| Error::Cache(format!("Redis URL 非法：{e}")))?;
                    let conn = ConnectionManager::new(client)
                        .await
                        .map_err(|e| Error::Cache(format!("Redis 连接失败：{e}")))?;
                    RedisKind::Single(conn)
                };

                Ok(Cache::Redis(RedisBackend {
                    kind,
                    url: u.to_string(),
                    cluster,
                }))
            }
        }
    }

    pub fn is_memory(&self) -> bool {
        matches!(self, Cache::Memory(_))
    }

    pub fn is_cluster(&self) -> bool {
        matches!(self, Cache::Redis(b) if b.cluster)
    }

    pub async fn ping(&self) -> Result<()> {
        match self {
            Cache::Memory(_) => Ok(()),
            Cache::Redis(b) => {
                let pong: String = with_conn!(&b.kind, |c| {
                    redis::cmd("PING")
                        .query_async(&mut c)
                        .await
                        .map_err(cache_err)?
                });
                if pong == "PONG" {
                    Ok(())
                } else {
                    Err(Error::Cache(format!("PING 返回 {pong}")))
                }
            }
        }
    }

    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        match self {
            Cache::Memory(m) => Ok(m.get(key).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| { c.get(key).await.map_err(cache_err) }),
        }
    }

    pub async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<()> {
        match self {
            Cache::Memory(m) => {
                m.set(key, value, ttl).await;
                Ok(())
            }
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                match ttl {
                    Some(d) => {
                        let _: () = c
                            .set_ex(key, value, d.as_secs().max(1))
                            .await
                            .map_err(cache_err)?;
                        Ok(())
                    }
                    None => {
                        let _: () = c.set(key, value).await.map_err(cache_err)?;
                        Ok(())
                    }
                }
            }),
        }
    }

    /// SET NX。返回 true 表示抢到了键（幂等键的「首次请求」）。
    pub async fn set_nx(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool> {
        match self {
            Cache::Memory(m) => Ok(m.set_nx(key, value, ttl).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                let set: Option<String> = match ttl {
                    Some(d) => redis::cmd("SET")
                        .arg(key)
                        .arg(value)
                        .arg("NX")
                        .arg("EX")
                        .arg(d.as_secs().max(1))
                        .query_async(&mut c)
                        .await
                        .map_err(cache_err)?,
                    None => redis::cmd("SET")
                        .arg(key)
                        .arg(value)
                        .arg("NX")
                        .query_async(&mut c)
                        .await
                        .map_err(cache_err)?,
                };
                Ok(set.is_some())
            }),
        }
    }

    pub async fn del(&self, key: &str) -> Result<()> {
        match self {
            Cache::Memory(m) => {
                m.del(key).await;
                Ok(())
            }
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                let _: () = c.del(key).await.map_err(cache_err)?;
                Ok(())
            }),
        }
    }

    /// 计数器自增，首次写入时设置 TTL。返回自增后的值。
    ///
    /// 用 Lua 保证「INCR + 首次补 TTL」原子：分两步做的话，进程在中间崩掉
    /// 会留下一个永远不过期的键，那个计数器从此只增不减。
    ///
    /// Cluster 下 `Script::invoke_async` 是安全的——脚本只碰一个 KEY，
    /// 落在同一 slot 上；多条 key 的脚本需要 hash tag，这里没有。
    pub async fn incr(&self, key: &str, ttl: Option<Duration>) -> Result<u64> {
        match self {
            Cache::Memory(m) => Ok(m.incr(key, ttl).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                match ttl {
                    None => c.incr(key, 1u64).await.map_err(cache_err),
                    Some(d) => {
                        const SCRIPT: &str = r"
                            local n = redis.call('INCR', KEYS[1])
                            if redis.call('TTL', KEYS[1]) < 0 then
                                redis.call('EXPIRE', KEYS[1], ARGV[1])
                            end
                            return n
                        ";
                        let n: u64 = redis::Script::new(SCRIPT)
                            .key(key)
                            .arg(d.as_secs().max(1))
                            .invoke_async(&mut c)
                            .await
                            .map_err(cache_err)?;
                        Ok(n)
                    }
                }
            }),
        }
    }

    /// 加入集合并续租（在线节点集合用）。
    pub async fn sadd(&self, key: &str, member: &str, ttl: Option<Duration>) -> Result<()> {
        match self {
            Cache::Memory(m) => {
                m.sadd(key, member, ttl).await;
                Ok(())
            }
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                let _: () = c.sadd(key, member).await.map_err(cache_err)?;
                if let Some(d) = ttl {
                    let _: () = c.expire(key, d.as_secs() as i64).await.map_err(cache_err)?;
                }
                Ok(())
            }),
        }
    }

    pub async fn srem(&self, key: &str, member: &str) -> Result<()> {
        match self {
            Cache::Memory(m) => {
                m.srem(key, member).await;
                Ok(())
            }
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                let _: () = c.srem(key, member).await.map_err(cache_err)?;
                Ok(())
            }),
        }
    }

    pub async fn smembers(&self, key: &str) -> Result<Vec<String>> {
        match self {
            Cache::Memory(m) => Ok(m.smembers(key).await),
            Cache::Redis(b) => {
                with_conn!(&b.kind, |c| { c.smembers(key).await.map_err(cache_err) })
            }
        }
    }

    pub async fn scard(&self, key: &str) -> Result<usize> {
        match self {
            Cache::Memory(m) => Ok(m.scard(key).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| { c.scard(key).await.map_err(cache_err) }),
        }
    }

    /// 写热榜并裁剪到 `cap`。返回 true 表示新成员（用于统计「新入榜」）。
    pub async fn zadd_trim(&self, key: &str, member: &str, score: f64, cap: usize) -> Result<bool> {
        match self {
            Cache::Memory(m) => Ok(m.zadd_trim(key, member, score, cap).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                // 先查是否已存在，才能返回准确的「新增」信号
                let score_now: Option<f64> = c.zscore(key, member).await.map_err(cache_err)?;
                let _: () = c.zadd(key, member, score).await.map_err(cache_err)?;
                // 保留分数最高的 cap 个：删掉 rank 0..=(len-cap-1)
                let len: usize = c.zcard(key).await.map_err(cache_err)?;
                if len > cap {
                    let stop = (len - cap) as isize - 1;
                    let _: () = c.zremrangebyrank(key, 0, stop).await.map_err(cache_err)?;
                }
                Ok(score_now.is_none())
            }),
        }
    }

    /// 升序区间（含两端）。
    pub async fn zrange(&self, key: &str, start: usize, stop: usize) -> Result<Vec<String>> {
        match self {
            Cache::Memory(m) => Ok(m.zrange(key, start, stop).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                c.zrange(key, start as isize, stop as isize)
                    .await
                    .map_err(cache_err)
            }),
        }
    }

    /// 降序前 `n` 个。
    pub async fn zrev_top(&self, key: &str, n: usize) -> Result<Vec<String>> {
        match self {
            Cache::Memory(m) => Ok(m.zrev_top(key, n).await),
            Cache::Redis(b) => with_conn!(&b.kind, |c| {
                if n == 0 {
                    return Ok(Vec::new());
                }
                c.zrevrange(key, 0, n as isize - 1).await.map_err(cache_err)
            }),
        }
    }

    /// 创建一个独立的订阅客户端。数据连接与订阅连接必须分开：
    /// Redis 进入订阅模式后不能再发普通命令。
    pub async fn broker(&self) -> Result<Broker> {
        match self {
            Cache::Memory(m) => Ok(Broker::memory(m.bus())),
            Cache::Redis(b) => Broker::connect(&b.url, b.cluster).await,
        }
    }
}

fn cache_err(e: redis::RedisError) -> Error {
    Error::Cache(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem() -> Cache {
        Cache::connect(None, false).await.unwrap()
    }

    #[tokio::test]
    async fn memory_backend_roundtrip() {
        let c = mem().await;
        assert!(c.is_memory());
        assert!(!c.is_cluster());
        c.set("k", "v", None).await.unwrap();
        assert_eq!(c.get("k").await.unwrap().as_deref(), Some("v"));
        c.del("k").await.unwrap();
        assert!(c.get("k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn idempotency_key_accepted_only_once() {
        let c = mem().await;
        let k = keys::idem("msg", "abc");
        assert!(c
            .set_nx(&k, "1", Some(Duration::from_secs(60)))
            .await
            .unwrap());
        assert!(!c
            .set_nx(&k, "1", Some(Duration::from_secs(60)))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn rate_counter_counts_within_window() {
        let c = mem().await;
        let k = keys::rate("post", "u1", "1m");
        for i in 1..=5 {
            assert_eq!(c.incr(&k, Some(Duration::from_secs(60))).await.unwrap(), i);
        }
    }

    #[tokio::test]
    async fn hot_board_keeps_top_n() {
        let c = mem().await;
        let k = keys::hot(&uuid::Uuid::nil());
        for i in 0..10 {
            c.zadd_trim(&k, &format!("m{i}"), i as f64, 3)
                .await
                .unwrap();
        }
        assert_eq!(
            c.zrev_top(&k, 3).await.unwrap(),
            vec!["m9".to_string(), "m8".to_string(), "m7".to_string()]
        );
    }

    #[tokio::test]
    async fn cluster_flag_without_url_falls_back_to_memory() {
        // 配了 Cluster 但忘了 REDIS_URL：必须退化成内存而不是 panic，
        // 同时 is_cluster 要如实返回 false（缓存层不能谎报自己的能力）。
        let c = Cache::connect(None, true).await.unwrap();
        assert!(c.is_memory());
        assert!(!c.is_cluster());
    }

    #[tokio::test]
    async fn zrange_returns_ascending_slice() {
        let c = mem().await;
        let k = keys::hot(&uuid::Uuid::nil());
        for i in 0..5 {
            c.zadd_trim(&k, &format!("m{i}"), i as f64, 10)
                .await
                .unwrap();
        }
        assert_eq!(
            c.zrange(&k, 1, 2).await.unwrap(),
            vec!["m1".to_string(), "m2".to_string()]
        );
    }
}
