//! 连接注册表：分片 + 每连接有界队列。
//!
//! # 为什么按 user_id 分片
//!
//! 一个用户的多个连接（手机、桌面、网页）必须落在同一个分片里，否则
//! 「同一用户的所有端同步已读游标」「踢掉该用户全部连接」这类操作要跨
//! 分片协调。按 `user_id` 哈希后，这些操作都退化成一次遍历。
//!
//! # 为什么每连接一个独立队列
//!
//! 广播时如果所有连接共用一个队列，一条慢连接会拖住全部接收方。给每个
//! 连接一个 `mpsc(256)` 之后，广播只做 `try_send`：成功就走，失败就
//! **直接断掉这条连接**。绝不阻塞——阻塞会让一个慢客户端拖垮整个分片。
//!
//! 断连不是惩罚，是保护：客户端重连后按 `seq` 补洞，丢的那条消息会回来。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use im_cache::Broker;
use im_shared::Config;

/// 广播载荷。包一层 `Arc` 是为了「一次编码、N 次引用计数 clone」——
/// 同一频道发 500 条连接，内存里只有一份字节。
pub type Payload = Arc<Vec<u8>>;

/// 每连接队列容量。256 条大约覆盖 30 秒的正常流量；溢出说明客户端
/// 已经跟不上，继续缓冲只会把内存耗光。
const CONN_QUEUE: usize = 256;

pub struct Conn {
    pub id: Uuid,
    pub user_id: Uuid,
    pub tx: mpsc::Sender<Payload>,
    pub channels: HashSet<Uuid>,
}

pub enum Cmd {
    Register {
        conn: Conn,
        ack: oneshot::Sender<std::result::Result<(), &'static str>>,
    },
    Unregister {
        conn_id: Uuid,
        ack: Option<oneshot::Sender<()>>,
    },
    Subscribe {
        conn_id: Uuid,
        channel_id: Uuid,
        ack: Option<oneshot::Sender<bool>>,
    },
    Unsubscribe {
        conn_id: Uuid,
        channel_id: Uuid,
    },
    /// 控制面指令：把某人从某频道踢出（取消订阅 + 通知客户端）。
    ///
    /// 由 `im:control` 通道驱动，而不是由 WS 连接自己的状态驱动——被踢的
    /// 人不会主动退订，他的连接在别处看来完全正常。
    Evict {
        user_id: Uuid,
        channel_id: Uuid,
    },
    /// 控制面指令：封号。断开该用户的**全部**连接，而不是退订某个频道。
    ///
    /// 与 `Evict` 的区别是语义上的：`Evict` 是「别看这个频道」，连接继续
    /// 活着；`KickUser` 是「这个身份不能再说话」，连接必须消失。
    KickUser {
        user_id: Uuid,
    },
    Deliver {
        channel_id: Uuid,
        payload: Payload,
    },
    Stats {
        ack: oneshot::Sender<Stats>,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub conns: usize,
    pub users: usize,
    pub channels: usize,
    pub dropped: u64,
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub per_user: usize,
    pub per_shard: usize,
}

/// 分片向 Hub 上报「本分片已经没有任何连接在听这个频道」。
///
/// 为什么必须上报：`subs` 里的引用计数如果只在 `unsubscribe_channel` 里减，
/// 那么**分片主动断开的连接**（队列溢出）永远不会减——那条连接是被
/// `deliver` 里的 `unregister` 摘掉的，走不到 `unsubscribe_channel`。
/// 结果就是 Redis 订阅任务永久存活、`subs` 条目只增不减，跑几周之后
/// 一个节点上挂着几万条没人听的订阅。用一条独立的上报通道，
/// 让两条摘除路径（正常关闭、队列溢出）都经过同一个出口。
type ReleaseTx = mpsc::UnboundedSender<(usize, Uuid)>;

struct Shard {
    conns: HashMap<Uuid, Conn>,
    by_user: HashMap<Uuid, HashSet<Uuid>>,
    by_channel: HashMap<Uuid, HashSet<Uuid>>,
    dropped: u64,
    limits: Limits,
    /// 本分片编号，上报时带上，Hub 用它从 `ChanSub.shards` 里摘。
    idx: usize,
    release: ReleaseTx,
}

impl Shard {
    fn new(idx: usize, limits: Limits, release: ReleaseTx) -> Self {
        Self {
            conns: HashMap::new(),
            by_user: HashMap::new(),
            by_channel: HashMap::new(),
            dropped: 0,
            limits,
            idx,
            release,
        }
    }

    /// 频道在本分片的最后一个连接走了。上报给 Hub。
    fn release_channel(&self, channel_id: Uuid) {
        let _ = self.release.send((self.idx, channel_id));
    }

    fn register(&mut self, conn: Conn) -> std::result::Result<(), &'static str> {
        if self.conns.len() >= self.limits.per_shard {
            return Err("分片连接数已满");
        }
        let per_user = self.by_user.get(&conn.user_id).map_or(0, |s| s.len());
        if per_user >= self.limits.per_user {
            return Err("同一用户连接数超限");
        }

        self.by_user
            .entry(conn.user_id)
            .or_default()
            .insert(conn.id);
        for ch in &conn.channels {
            self.by_channel.entry(*ch).or_default().insert(conn.id);
        }
        self.conns.insert(conn.id, conn);
        Ok(())
    }

    fn unregister(&mut self, conn_id: Uuid) {
        let Some(conn) = self.conns.remove(&conn_id) else {
            return;
        };
        if let Some(set) = self.by_user.get_mut(&conn.user_id) {
            set.remove(&conn_id);
            if set.is_empty() {
                self.by_user.remove(&conn.user_id);
            }
        }
        for ch in &conn.channels {
            if let Some(set) = self.by_channel.get_mut(ch) {
                set.remove(&conn_id);
                if set.is_empty() {
                    self.by_channel.remove(ch);
                    self.release_channel(*ch);
                }
            }
        }
        // conn.tx 在这里被 drop：写侧 recv() 立刻返回 None，socket 关闭
    }

    fn subscribe(&mut self, conn_id: Uuid, channel_id: Uuid) -> bool {
        let Some(conn) = self.conns.get_mut(&conn_id) else {
            return false;
        };
        if !conn.channels.insert(channel_id) {
            return false;
        }
        self.by_channel
            .entry(channel_id)
            .or_default()
            .insert(conn_id);
        true
    }

    fn unsubscribe(&mut self, conn_id: Uuid, channel_id: Uuid) {
        if let Some(conn) = self.conns.get_mut(&conn_id) {
            conn.channels.remove(&channel_id);
        }
        if let Some(set) = self.by_channel.get_mut(&channel_id) {
            set.remove(&conn_id);
            if set.is_empty() {
                self.by_channel.remove(&channel_id);
                self.release_channel(channel_id);
            }
        }
    }

    /// 把某人从这个频道的所有连接上摘下来。
    ///
    /// 返回被摘掉的连接数，只用于日志。注意这里**不关连接**：他可能还在
    /// 其他频道里正常聊天，只是不该再收到这个频道的东西。客户端收到
    /// `channel.revoked` 之后应当把该频道从本地列表移除。
    fn evict_from_channel(&mut self, user_id: Uuid, channel_id: Uuid) -> usize {
        let Some(conn_ids) = self.by_user.get(&user_id).cloned() else {
            return 0;
        };
        let mut evicted = 0;
        for cid in conn_ids {
            let listening = self
                .conns
                .get(&cid)
                .is_some_and(|c| c.channels.contains(&channel_id));
            if !listening {
                continue;
            }
            self.unsubscribe(cid, channel_id);
            if let Some(c) = self.conns.get(&cid) {
                // 队列满就丢掉这一帧：连接已经被判为慢客户端，下次广播
                // 会被摘除，那时订阅也一并没了。
                let _ = c.tx.try_send(Arc::new(
                    serde_json::json!({"type":"channel.revoked","channel_id":channel_id})
                        .to_string()
                        .into_bytes(),
                ));
            }
            evicted += 1;
        }
        evicted
    }

    /// 封号：摘掉该用户的全部连接。
    ///
    /// 先发一帧 `session.revoked` 再断，是为了让客户端知道「别立刻重连」。
    /// 不发这一帧，客户端只会看到 socket 被关，按断线重连逻辑一秒后回来，
    /// 再被 401 顶出去——一个封号动作能换来一场重连风暴。
    fn kick_user(&mut self, user_id: Uuid) -> usize {
        let Some(conn_ids) = self.by_user.get(&user_id).cloned() else {
            return 0;
        };
        let frame = Arc::new(
            serde_json::json!({
                "type": "session.revoked",
                "reason": "account_disabled",
            })
            .to_string()
            .into_bytes(),
        );
        for cid in &conn_ids {
            if let Some(c) = self.conns.get(cid) {
                // 队列满说明这条连接本来就要被摘，忽略失败即可。
                let _ = c.tx.try_send(frame.clone());
            }
        }
        for cid in &conn_ids {
            // drop 发送端 → 写侧 recv() 返回 None → socket 关闭
            self.unregister(*cid);
        }
        conn_ids.len()
    }

    /// 广播。队列满的连接立刻摘除——见模块头部说明。
    fn deliver(&mut self, channel_id: Uuid, payload: Payload) {
        let Some(targets) = self.by_channel.get(&channel_id).cloned() else {
            return;
        };
        let mut dead = Vec::new();
        for cid in targets {
            let Some(conn) = self.conns.get(&cid) else {
                dead.push(cid);
                continue;
            };
            if conn.tx.try_send(payload.clone()).is_err() {
                self.dropped += 1;
                tracing::warn!(conn_id = %cid, user_id = %conn.user_id, "连接队列已满，主动断开");
                dead.push(cid);
            }
        }
        for cid in dead {
            self.unregister(cid);
        }
    }

    fn stats(&self) -> Stats {
        Stats {
            conns: self.conns.len(),
            users: self.by_user.len(),
            channels: self.by_channel.len(),
            dropped: self.dropped,
        }
    }
}

/// 一个频道在本节点上的订阅状态。
///
/// 只维护「哪些分片还在听」，不维护「几条连接在听」。连接数变化不需要
/// Hub 知道——分片自己就是权威，只要它报告「最后一个也走了」，Hub 摘掉
/// 对应分片即可。少一份需要同步的计数，就少一类漂移 bug。
struct ChanSub {
    shards: Arc<std::sync::Mutex<HashSet<usize>>>,
    task: JoinHandle<()>,
}

pub struct Hub {
    shards: Vec<mpsc::Sender<Cmd>>,
    broker: Broker,
    subs: tokio::sync::Mutex<HashMap<Uuid, ChanSub>>,
    shard_count: usize,
}

impl Hub {
    pub async fn start(cfg: &Config, broker: Broker) -> Arc<Self> {
        let shard_count = cfg.shards.max(1);
        let limits = Limits {
            per_user: cfg.max_conn_per_user,
            per_shard: cfg.max_conn_per_shard,
        };

        let mut shards = Vec::with_capacity(shard_count);
        // 分片 → Hub 的释放上报通道。无界：上报只在「某频道最后一个连接
        // 走掉」时发生，频率远低于广播，积压风险可以忽略；反过来有界通道
        // 在 Hub 忙时会让分片阻塞，那才是真问题。
        let (release_tx, mut release_rx) = mpsc::unbounded_channel::<(usize, Uuid)>();

        for i in 0..shard_count {
            // 每个分片 1024 的消息槽：分片内部是单 task 串行处理，
            // 队列只是削峰，不需要很大。
            let (tx, mut rx) = mpsc::channel::<Cmd>(1024);
            let rel = release_tx.clone();
            tokio::spawn(async move {
                let mut shard = Shard::new(i, limits, rel);
                tracing::debug!(shard = i, "分片已启动");
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        Cmd::Register { conn, ack } => {
                            let r = shard.register(conn);
                            let _ = ack.send(r);
                        }
                        Cmd::Unregister { conn_id, ack } => {
                            shard.unregister(conn_id);
                            if let Some(a) = ack {
                                let _ = a.send(());
                            }
                        }
                        Cmd::Subscribe {
                            conn_id,
                            channel_id,
                            ack,
                        } => {
                            let ok = shard.subscribe(conn_id, channel_id);
                            if let Some(a) = ack {
                                let _ = a.send(ok);
                            }
                        }
                        Cmd::Unsubscribe {
                            conn_id,
                            channel_id,
                        } => shard.unsubscribe(conn_id, channel_id),
                        Cmd::Evict {
                            user_id,
                            channel_id,
                        } => {
                            let n = shard.evict_from_channel(user_id, channel_id);
                            if n > 0 {
                                tracing::info!(%user_id, %channel_id, conns = n, "已按控制面指令撤销频道订阅");
                            }
                        }
                        Cmd::KickUser { user_id } => {
                            let n = shard.kick_user(user_id);
                            if n > 0 {
                                tracing::info!(%user_id, conns = n, "已按封号指令断开连接");
                            }
                        }
                        Cmd::Deliver {
                            channel_id,
                            payload,
                        } => shard.deliver(channel_id, payload),
                        Cmd::Stats { ack } => {
                            let _ = ack.send(shard.stats());
                        }
                    }
                }
            });
            shards.push(tx);
        }

        let hub = Arc::new(Self {
            shards,
            broker,
            subs: tokio::sync::Mutex::new(HashMap::new()),
            shard_count,
        });

        // 消费释放上报。单独一个 task 而不是在 `unsubscribe_channel` 里
        // 顺手做，是因为队列溢出断连的路径根本没有调用方可以「顺手做」。
        {
            let hub = hub.clone();
            tokio::spawn(async move {
                while let Some((idx, channel_id)) = release_rx.recv().await {
                    hub.release_shard(channel_id, idx).await;
                }
            });
        }

        // 控制面。每个节点都订阅，因为「谁该被踢」这件事只有发布方知道，
        // 而接收方（某个网关节点）没有任何理由提前知道。
        {
            let hub = hub.clone();
            tokio::spawn(async move { hub.control_loop().await });
        }

        hub
    }

    /// 常驻订阅 `im:control`。
    ///
    /// # 为什么这里要重连
    ///
    /// 频道订阅任务断了只会丢广播，客户端按 seq 补洞；控制面断了会变成
    /// 「踢了人但对方的连接还在听」——一个安静的安全问题。所以这里包一层
    /// 无限重试，并且失败也绝不退出循环。
    async fn control_loop(self: Arc<Self>) {
        loop {
            let mut sub = match self
                .broker
                .subscribe(&[im_cache::keys::control().to_string()])
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, "订阅控制面失败，1 秒后重试");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };

            while let Some(msg) = sub.next().await {
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&msg.payload) else {
                    // 控制面的载荷格式变了（或混进了别的东西）：忽略这一条，
                    // 不要因为一条坏消息就把订阅循环打断。
                    tracing::warn!("控制面收到无法解析的载荷");
                    continue;
                };

                match v.get("type").and_then(|x| x.as_str()) {
                    Some("channel.member.removed") => {
                        let cid = v
                            .get("channel_id")
                            .and_then(|x| x.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok());
                        let uid = v
                            .get("user_id")
                            .and_then(|x| x.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok());

                        if let (Some(cid), Some(uid)) = (cid, uid) {
                            self.evict_from_channel(uid, cid).await;
                        }
                    }
                    Some("user.banned") => {
                        if let Some(uid) = v
                            .get("user_id")
                            .and_then(|x| x.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok())
                        {
                            self.kick_user(uid).await;
                        }
                    }
                    other => {
                        // 未知控制指令：记录但不处理。后续还会加（解散频道、
                        // 强制下线单设备），旧节点收到新指令时不能崩。
                        tracing::debug!(?other, "忽略未知控制指令");
                    }
                }
            }

            tracing::warn!("控制面订阅结束，1 秒后重连");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// 把控制面事件翻译成一次分片指令。
    async fn evict_from_channel(&self, user_id: Uuid, channel_id: Uuid) {
        let idx = self.shard_of(user_id);
        // 用户的连接只可能在他那个分片上（按 user_id 哈希），所以只发一路。
        let _ = self.shards[idx]
            .send(Cmd::Evict {
                user_id,
                channel_id,
            })
            .await;
    }

    /// 封号：把指令投给该用户所在的分片。
    ///
    /// 同一用户的连接必然在同一分片（按 `user_id` 哈希），所以这里只发
    /// 一路——不需要广播给所有分片再各自过滤。
    async fn kick_user(&self, user_id: Uuid) {
        let idx = self.shard_of(user_id);
        let _ = self.shards[idx].send(Cmd::KickUser { user_id }).await;
    }

    fn shard_of(&self, user_id: Uuid) -> usize {
        // FNV-1a：跨进程稳定。不能用 DefaultHasher——它每次运行种子不同，
        // 会出现「重连后落到别的分片、本地订阅状态全丢」。
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in user_id.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        (h % self.shard_count as u64) as usize
    }

    pub async fn register(&self, conn: Conn) -> std::result::Result<(), &'static str> {
        let idx = self.shard_of(conn.user_id);
        let (ack_tx, ack_rx) = oneshot::channel();
        self.shards[idx]
            .send(Cmd::Register { conn, ack: ack_tx })
            .await
            .map_err(|_| "分片已退出")?;
        ack_rx.await.map_err(|_| "注册被中断")?
    }

    pub async fn unregister(&self, user_id: Uuid, conn_id: Uuid) {
        let idx = self.shard_of(user_id);
        let _ = self.shards[idx]
            .send(Cmd::Unregister { conn_id, ack: None })
            .await;
    }

    /// 订阅频道。第一次订阅时拉起一个 Redis 订阅任务，最后一个退订时关掉——
    /// 节点只订阅「本地真的有接收者」的频道，而不是全量扇出。
    pub async fn subscribe_channel(&self, user_id: Uuid, conn_id: Uuid, channel_id: Uuid) {
        let idx = self.shard_of(user_id);
        let inserted = {
            let (ack_tx, ack_rx) = oneshot::channel();
            if self.shards[idx]
                .send(Cmd::Subscribe {
                    conn_id,
                    channel_id,
                    ack: Some(ack_tx),
                })
                .await
                .is_err()
            {
                return;
            }
            ack_rx.await.unwrap_or(false)
        };
        if !inserted {
            return; // 这条连接已经订阅过
        }

        let mut subs = self.subs.lock().await;
        if let Some(entry) = subs.get_mut(&channel_id) {
            entry
                .shards
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(idx);
            return;
        }

        let topic = im_cache::keys::channel_fanout(&channel_id);
        let broker = self.broker.clone();
        let shards: Vec<mpsc::Sender<Cmd>> = self.shards.clone();
        let shard_map = Arc::new(std::sync::Mutex::new(HashSet::from([idx])));
        let shared = shard_map.clone();

        let task = tokio::spawn(async move {
            let mut sub = match broker.subscribe(&[topic]).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, channel = %channel_id, "订阅频道失败");
                    return;
                }
            };
            while let Some(msg) = sub.next().await {
                let payload: Payload = Arc::new(msg.payload);
                let targets: Vec<usize> = {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.iter().copied().collect()
                };
                for i in targets {
                    // 分片队列满时丢弃这一条：客户端的 seq 补洞会兜住，
                    // 而阻塞在这里会把订阅任务本身卡死。
                    if shards[i]
                        .try_send(Cmd::Deliver {
                            channel_id,
                            payload: payload.clone(),
                        })
                        .is_err()
                    {
                        tracing::warn!("分片队列已满，丢弃广播");
                    }
                }
            }
            tracing::info!(channel = %channel_id, "频道订阅已结束");
        });

        subs.insert(
            channel_id,
            ChanSub {
                shards: shard_map,
                task,
            },
        );
    }

    /// 某个分片不再需要这个频道了。分片集合空了就断掉 Redis 订阅。
    async fn release_shard(&self, channel_id: Uuid, idx: usize) {
        let mut subs = self.subs.lock().await;
        let Some(entry) = subs.get(&channel_id) else {
            return;
        };
        let empty = {
            let mut g = entry.shards.lock().unwrap_or_else(|e| e.into_inner());
            g.remove(&idx);
            g.is_empty()
        };
        if empty {
            if let Some(e) = subs.remove(&channel_id) {
                e.task.abort();
                tracing::debug!(channel = %channel_id, "无本地订阅者，停止 Redis 订阅");
            }
        }
    }

    pub async fn unsubscribe_channel(&self, user_id: Uuid, conn_id: Uuid, channel_id: Uuid) {
        let idx = self.shard_of(user_id);
        // 不在本地减计数：分片在「该频道在本分片已经没有连接」时会走
        // `release_channel` 上报，统一由 `release_shard` 处理。这里只负责
        // 把指令送到分片。
        let _ = self.shards[idx]
            .send(Cmd::Unsubscribe {
                conn_id,
                channel_id,
            })
            .await;
    }

    pub async fn stats(&self) -> Stats {
        let mut total = Stats::default();
        for sh in &self.shards {
            let (tx, rx) = oneshot::channel();
            if sh.send(Cmd::Stats { ack: tx }).await.is_err() {
                continue;
            }
            if let Ok(s) = rx.await {
                total.conns += s.conns;
                total.users += s.users;
                total.channels += s.channels;
                total.dropped += s.dropped;
            }
        }
        total
    }

    pub async fn subscribed_channels(&self) -> usize {
        self.subs.lock().await.len()
    }
}

/// 心跳间隔。25 秒选得比多数中间设备的空闲超时（60s）短一半，
/// 避免 NAT 静默回收连接。
pub const HEARTBEAT: Duration = Duration::from_secs(25);
/// 多久没收到客户端任何帧就判定连接已死。
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(75);

pub fn conn_queue_size() -> usize {
    CONN_QUEUE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shard(
        idx: usize,
        per_user: usize,
        per_shard: usize,
    ) -> (Shard, mpsc::UnboundedReceiver<(usize, Uuid)>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Shard::new(
                idx,
                Limits {
                    per_user,
                    per_shard,
                },
                tx,
            ),
            rx,
        )
    }

    /// 造一个连接，返回它和必须保活的接收端——接收端一 drop，
    /// `try_send` 就会返回 Closed，把「队列满」和「对端已关」混在一起。
    fn conn(user_id: Uuid, cap: usize) -> (Conn, mpsc::Receiver<Payload>) {
        let (tx, rx) = mpsc::channel(cap);
        (
            Conn {
                id: Uuid::now_v7(),
                user_id,
                tx,
                channels: HashSet::new(),
            },
            rx,
        )
    }

    #[test]
    fn per_user_limit_is_enforced() {
        let (mut s, _r) = shard(0, 2, 100);
        let uid = Uuid::now_v7();

        let (c1, _rx1) = conn(uid, 8);
        let (c2, _rx2) = conn(uid, 8);
        let (c3, _rx3) = conn(uid, 8);

        assert!(s.register(c1).is_ok());
        assert!(s.register(c2).is_ok());
        assert_eq!(s.register(c3), Err("同一用户连接数超限"));
        assert_eq!(s.stats().conns, 2);
    }

    /// 队列填满时必须断连，而不是阻塞或静默丢弃。
    #[test]
    fn slow_connection_is_dropped_not_blocked() {
        let (mut s, mut rel) = shard(0, 10, 100);
        let uid = Uuid::now_v7();
        let channel = Uuid::now_v7();

        let (c, mut rx) = conn(uid, 1);
        let cid = c.id;
        s.register(c).unwrap();
        s.subscribe(cid, channel);

        // 把唯一一个槽占掉，下一条必然塞不进去
        rx.try_recv().unwrap_err();
        // 先塞一条，让队列达到容量
        s.conns
            .get(&cid)
            .unwrap()
            .tx
            .try_send(Arc::new(vec![1]))
            .unwrap();

        s.deliver(channel, Arc::new(vec![2]));

        assert_eq!(s.stats().conns, 0, "队列满的连接应当被摘除");
        assert_eq!(s.stats().dropped, 1);
        // 摘除后该频道在本分片已空，必须上报释放
        let (idx, ch) = rel.try_recv().expect("应当上报释放");
        assert_eq!(idx, 0);
        assert_eq!(ch, channel);
    }

    /// 最后一个连接退订才上报；还有一个在听就不该上报。
    #[test]
    fn release_only_when_shard_has_no_listener_left() {
        let (mut s, mut rel) = shard(3, 10, 100);
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let channel = Uuid::now_v7();

        let (ca, _ra) = conn(a, 8);
        let (cb, _rb) = conn(b, 8);
        let ida = ca.id;
        let idb = cb.id;
        s.register(ca).unwrap();
        s.register(cb).unwrap();
        s.subscribe(ida, channel);
        s.subscribe(idb, channel);

        s.unsubscribe(ida, channel);
        assert!(rel.try_recv().is_err(), "还有连接在听，不该上报释放");

        s.unsubscribe(idb, channel);
        let (idx, ch) = rel.try_recv().expect("最后一个走了，必须上报");
        assert_eq!(idx, 3);
        assert_eq!(ch, channel);
    }

    /// 连接整体关闭（不是逐个退订）也要能触发释放。
    #[test]
    fn unregister_releases_channels() {
        let (mut s, mut rel) = shard(1, 10, 100);
        let uid = Uuid::now_v7();
        let ch1 = Uuid::now_v7();
        let ch2 = Uuid::now_v7();

        let (c, _r) = conn(uid, 8);
        let cid = c.id;
        s.register(c).unwrap();
        s.subscribe(cid, ch1);
        s.subscribe(cid, ch2);

        s.unregister(cid);

        let mut got = Vec::new();
        while let Ok(v) = rel.try_recv() {
            got.push(v.1);
        }
        got.sort();
        let mut want = vec![ch1, ch2];
        want.sort();
        assert_eq!(got, want);
    }

    /// 被踢出频道：连接保持，只是不再收这个频道的东西。
    #[test]
    fn evict_drops_one_channel_but_keeps_the_connection() {
        let (mut s, _rel) = shard(0, 10, 100);
        let uid = Uuid::now_v7();
        let kicked = Uuid::now_v7();
        let other = Uuid::now_v7();

        let (c, mut rx) = conn(uid, 16);
        let cid = c.id;
        s.register(c).unwrap();
        s.subscribe(cid, kicked);
        s.subscribe(cid, other);

        let n = s.evict_from_channel(uid, kicked);
        assert_eq!(n, 1);
        assert_eq!(s.stats().conns, 1, "连接本身不该被关掉");
        assert!(
            !s.by_channel.contains_key(&kicked),
            "该频道的订阅必须摘干净"
        );
        assert!(s.by_channel.contains_key(&other), "其他频道不受影响");

        // 客户端会收到一帧，用来把频道从本地列表里移除
        let frame = String::from_utf8(
            rx.try_recv()
                .expect("应当收到 channel.revoked")
                .as_ref()
                .clone(),
        )
        .unwrap();
        assert!(frame.contains("channel.revoked"));
        assert!(frame.contains(&kicked.to_string()));
    }

    /// 一个用户有多条连接时，全部都要被摘掉——否则换个端就能继续偷听。
    #[test]
    fn evict_covers_every_connection_of_the_user() {
        let (mut s, _rel) = shard(0, 10, 100);
        let uid = Uuid::now_v7();
        let ch = Uuid::now_v7();

        let (c1, _r1) = conn(uid, 16);
        let (c2, _r2) = conn(uid, 16);
        let id1 = c1.id;
        let id2 = c2.id;
        s.register(c1).unwrap();
        s.register(c2).unwrap();
        s.subscribe(id1, ch);
        s.subscribe(id2, ch);

        assert_eq!(s.evict_from_channel(uid, ch), 2);
        assert!(!s.by_channel.contains_key(&ch));
        assert_eq!(s.stats().conns, 2);
    }

    /// 没订阅这个频道的人不该被计为「摘掉了一条」。
    #[test]
    fn evict_is_a_noop_for_users_who_were_not_listening() {
        let (mut s, _rel) = shard(0, 10, 100);
        let uid = Uuid::now_v7();
        let (c, _r) = conn(uid, 16);
        s.register(c).unwrap();

        assert_eq!(s.evict_from_channel(uid, Uuid::now_v7()), 0);
        assert_eq!(s.stats().conns, 1);
    }
}
