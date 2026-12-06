//! 进程内缓存后端。**只为开发与单测存在**，不是 Redis 的替代品。
//!
//! 用途只有两个：
//! 1. 本机没有 Redis 时也能把服务跑起来（`REDIS_URL` 留空即走这里）；
//! 2. 单测里可以确定性地验证限流/幂等/在线租约的行为，不需要起容器。
//!
//! 明确不做的事：持久化、跨进程共享、LFU 淘汰、Cluster。生产环境把
//! `REDIS_URL` 配上，这套代码就完全不参与运行。

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use crate::broker::Message;

struct Entry {
    value: String,
    expire_at: Option<Instant>,
}

impl Entry {
    fn alive(&self, now: Instant) -> bool {
        self.expire_at.is_none_or(|t| t > now)
    }
}

/// `f64` 的全序包装。Redis 允许 ±inf、不允许 NaN；NaN 归一成 `+inf`，
/// 保证 `BTreeMap` 的比较不会 panic。
#[derive(Debug, Clone, Copy, PartialEq)]
struct SortF64(f64);

impl SortF64 {
    fn new(v: f64) -> Self {
        Self(if v.is_nan() { f64::INFINITY } else { v })
    }
}

impl Eq for SortF64 {}

impl Ord for SortF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.partial_cmp(&other.0).unwrap_or(Ordering::Equal)
    }
}

impl PartialOrd for SortF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct ZSet {
    /// (score, member) → ()。score 主序，同分按 member 字典序，与 Redis ZSET 一致。
    map: BTreeMap<(SortF64, String), ()>,
    expire_at: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    kv: HashMap<String, Entry>,
    sets: HashMap<String, (HashSet<String>, Option<Instant>)>,
    zsets: HashMap<String, ZSet>,
}

pub struct Memory {
    inner: Mutex<Inner>,
    /// 进程内广播总线。Redis 后端用 pub/sub，内存后端用 tokio broadcast，
    /// 上层代码看到的是同一个 `Broker` 抽象。
    bus: broadcast::Sender<Message>,
}

impl Default for Memory {
    fn default() -> Self {
        let (bus, _) = broadcast::channel(1024);
        Self {
            inner: Mutex::new(Inner::default()),
            bus,
        }
    }
}

impl Memory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bus(&self) -> broadcast::Sender<Message> {
        self.bus.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // 内存后端里没有跨 await 的临界区，poison 只可能来自别的线程 panic；
        // 此时继续用旧数据比二次 panic 更安全。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn get(&self, key: &str) -> Option<String> {
        let now = Instant::now();
        let mut g = self.lock();
        match g.kv.get(key) {
            Some(e) if e.alive(now) => Some(e.value.clone()),
            Some(_) => {
                g.kv.remove(key);
                None
            }
            None => None,
        }
    }

    pub async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) {
        let mut g = self.lock();
        g.kv.insert(
            key.to_string(),
            Entry {
                value: value.to_string(),
                expire_at: ttl.map(|d| Instant::now() + d),
            },
        );
    }

    /// SET NX。已存在（且未过期）返回 false。
    pub async fn set_nx(&self, key: &str, value: &str, ttl: Option<Duration>) -> bool {
        let now = Instant::now();
        let mut g = self.lock();
        if g.kv.get(key).is_some_and(|e| e.alive(now)) {
            return false;
        }
        g.kv.insert(
            key.to_string(),
            Entry {
                value: value.to_string(),
                expire_at: ttl.map(|d| now + d),
            },
        );
        true
    }

    pub async fn del(&self, key: &str) {
        let mut g = self.lock();
        g.kv.remove(key);
        g.sets.remove(key);
        g.zsets.remove(key);
    }

    /// 自增并返回新值。key 不存在（或已过期）时从 1 开始并设置 TTL。
    pub async fn incr(&self, key: &str, ttl: Option<Duration>) -> u64 {
        let now = Instant::now();
        let mut g = self.lock();

        let dead = g.kv.get(key).is_none_or(|e| !e.alive(now));
        if dead {
            g.kv.insert(
                key.to_string(),
                Entry {
                    value: "1".into(),
                    expire_at: ttl.map(|d| now + d),
                },
            );
            return 1;
        }

        let e = g.kv.get_mut(key).expect("上面已确认存活");
        let n = e.value.parse::<u64>().unwrap_or(0) + 1;
        e.value = n.to_string();
        n
    }

    pub async fn sadd(&self, key: &str, member: &str, ttl: Option<Duration>) {
        let now = Instant::now();
        let mut g = self.lock();
        let slot = g
            .sets
            .entry(key.to_string())
            .or_insert_with(|| (HashSet::new(), ttl.map(|d| now + d)));
        if slot.1.is_some_and(|t| t <= now) {
            slot.0.clear();
        }
        slot.0.insert(member.to_string());
        slot.1 = ttl.map(|d| now + d); // 每次写都续租：表达「还在线」
    }

    pub async fn srem(&self, key: &str, member: &str) {
        let mut g = self.lock();
        if let Some((set, _)) = g.sets.get_mut(key) {
            set.remove(member);
        }
    }

    pub async fn smembers(&self, key: &str) -> Vec<String> {
        let now = Instant::now();
        let mut g = self.lock();
        match g.sets.get(key) {
            Some((set, exp)) if exp.is_none_or(|t| t > now) => {
                let mut v: Vec<String> = set.iter().cloned().collect();
                v.sort();
                v
            }
            Some(_) => {
                g.sets.remove(key);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    pub async fn scard(&self, key: &str) -> usize {
        self.smembers(key).await.len()
    }

    /// 写入热榜并把长度裁到 `cap`（保留分数最高的 `cap` 个）。
    /// 返回 true 表示是新成员。
    pub async fn zadd_trim(&self, key: &str, member: &str, score: f64, cap: usize) -> bool {
        let now = Instant::now();
        let mut g = self.lock();

        let z = g.zsets.entry(key.to_string()).or_insert_with(|| ZSet {
            map: BTreeMap::new(),
            expire_at: None,
        });
        if z.expire_at.is_some_and(|t| t <= now) {
            z.map.clear();
        }

        let existed = z.map.keys().any(|(_, m)| m == member);
        z.map.insert((SortF64::new(score), member.to_string()), ());

        while z.map.len() > cap.max(1) {
            let first = z.map.keys().next().cloned();
            match first {
                Some(k) => {
                    z.map.remove(&k);
                }
                None => break,
            }
        }
        !existed
    }

    /// 升序区间 [start, stop]（含两端），与 `ZRANGE key start stop` 一致。
    pub async fn zrange(&self, key: &str, start: usize, stop: usize) -> Vec<String> {
        let now = Instant::now();
        let mut g = self.lock();
        let Some(z) = g.zsets.get(key) else {
            return Vec::new();
        };
        if z.expire_at.is_some_and(|t| t <= now) {
            g.zsets.remove(key);
            return Vec::new();
        }
        if stop < start {
            return Vec::new();
        }
        z.map
            .keys()
            .skip(start)
            .take(stop - start + 1)
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// 降序取前 `n` 个，热榜读取用。
    pub async fn zrev_top(&self, key: &str, n: usize) -> Vec<String> {
        let now = Instant::now();
        let mut g = self.lock();
        let Some(z) = g.zsets.get(key) else {
            return Vec::new();
        };
        if z.expire_at.is_some_and(|t| t <= now) {
            g.zsets.remove(key);
            return Vec::new();
        }
        z.map.keys().rev().take(n).map(|(_, m)| m.clone()).collect()
    }

    /// 单测用：直接看内部条目数，验证过期清理生效。
    #[cfg(test)]
    pub fn raw_len(&self) -> (usize, usize, usize) {
        let g = self.lock();
        (g.kv.len(), g.sets.len(), g.zsets.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_nx_is_exclusive() {
        let m = Memory::new();
        assert!(m.set_nx("k", "a", None).await);
        assert!(!m.set_nx("k", "b", None).await);
        assert_eq!(m.get("k").await.as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn incr_starts_at_one_and_climbs() {
        let m = Memory::new();
        assert_eq!(m.incr("c", None).await, 1);
        assert_eq!(m.incr("c", None).await, 2);
        assert_eq!(m.incr("c", None).await, 3);
    }

    #[tokio::test]
    async fn expired_key_is_invisible_and_cleaned() {
        let m = Memory::new();
        m.set("t", "v", Some(Duration::from_millis(1))).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(m.get("t").await.is_none());
        assert_eq!(m.raw_len().0, 0, "过期项应在读取时被清理");
    }

    #[tokio::test]
    async fn set_membership_and_renew() {
        let m = Memory::new();
        m.sadd("p", "node-a", None).await;
        m.sadd("p", "node-a", None).await;
        m.sadd("p", "node-b", None).await;
        assert_eq!(m.scard("p").await, 2);
        m.srem("p", "node-a").await;
        assert_eq!(m.smembers("p").await, vec!["node-b".to_string()]);
    }

    #[tokio::test]
    async fn zset_orders_by_score_then_member_and_trims() {
        let m = Memory::new();
        m.zadd_trim("h", "a", 1.0, 3).await;
        m.zadd_trim("h", "b", 3.0, 3).await;
        m.zadd_trim("h", "c", 2.0, 3).await;
        assert_eq!(m.zrange("h", 0, 10).await, vec!["a", "c", "b"]);

        // 超出容量 → 挤掉最低分的 a
        m.zadd_trim("h", "d", 4.0, 3).await;
        assert_eq!(m.zrange("h", 0, 10).await, vec!["c", "b", "d"]);
        assert_eq!(m.zrev_top("h", 2).await, vec!["d", "b"]);
    }

    #[tokio::test]
    async fn zset_same_score_breaks_tie_by_member() {
        let m = Memory::new();
        m.zadd_trim("h", "b", 1.0, 10).await;
        m.zadd_trim("h", "a", 1.0, 10).await;
        assert_eq!(m.zrange("h", 0, 10).await, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn zadd_reports_new_membership() {
        let m = Memory::new();
        assert!(m.zadd_trim("h", "a", 1.0, 10).await);
        assert!(!m.zadd_trim("h", "a", 2.0, 10).await);
    }
}
