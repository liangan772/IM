//! 广播总线。跨节点扇出用 Redis pub/sub，单进程开发用 tokio broadcast。
//!
//! 一条消息从 API 节点产生，要被所有挂着订阅者的网关节点收到。所以
//! **发布和订阅必须是两个独立连接**：Redis 客户端进入订阅模式后就不能再
//! 发普通命令了，用同一个 `ConnectionManager` 会直接报错。
//!
//! # 单节点与 Cluster 的 pub/sub 是两套机制
//!
//! 单节点只要一条连接 `SUBSCRIBE` 就完事。Cluster 不行：redis-rs 0.27
//! 的 `PubSub` 只能连单个节点，而 Cluster 的客户端在 0.32 之前根本不支持
//! 订阅——**推送消息需要 RESP3 协议加一条独立的 push 通道**。
//!
//! 0.32 的 `ClusterClientBuilder::push_sender` 提供了这条路：所有订阅消息
//! 从**一个共享的 mpsc 通道**出来，而不是每条订阅一个大 stream。这带来一个
//! 必须自己解决的问题：共享通道分不清「这条消息属于哪个订阅」。所以这里
//! 有一张按频道名索引的路由表。
//!
//! 为什么不给每个订阅单独建一个 `ClusterClient`：每个 client 都要维护一份
//! 集群拓扑（定期 `CLUSTER SLOTS`）。网关订阅的频道数等于「本节点有接收者
//! 的频道数」，几百到几千——那是几百份拓扑，纯粹浪费。
//!
//! # 关于 `SSUBSCRIBE`
//!
//! sharded pub/sub 是**带宽优化**，不是正确性要求：它让消息只发给 slot
//! 所属的节点，而不是全集群广播。我们的语义是「所有网关节点都要收到同一个
//! 频道的消息」，普通 `SUBSCRIBE` 恰好就是这个语义，而且它在 Cluster 里本来
//! 就是全集群传播的。所以这里用普通订阅，`ssubscribe` 留到单频道流量成为
//! 瓶颈时再说（届时只改这一个函数）。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;

use im_shared::{Error, Result};

#[derive(Debug, Clone)]
pub struct Message {
    pub channel: String,
    pub payload: Vec<u8>,
}

impl Message {
    pub fn text(&self) -> Result<&str> {
        std::str::from_utf8(&self.payload)
            .map_err(|e| Error::Cache(format!("广播载荷不是合法 UTF-8：{e}")))
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.payload)
            .map_err(|e| Error::Cache(format!("广播载荷 JSON 解析失败：{e}")))
    }
}

#[derive(Clone)]
pub struct Broker {
    inner: BrokerInner,
}

// 同 `Cache`：Broker 每个进程只有一两个实例，不值得为体积做间接层。
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
enum BrokerInner {
    Memory {
        tx: tokio::sync::broadcast::Sender<Message>,
    },
    Redis {
        client: redis::Client,
        conn: redis::aio::ConnectionManager,
    },
    Cluster {
        client: redis::cluster::ClusterClient,
        routes: Arc<RouteTable>,
    },
}

/// 一条订阅的路由：这批频道上的消息应当送到这个 sender。
struct Route {
    id: uuid::Uuid,
    channels: HashSet<String>,
    tx: tokio::sync::mpsc::UnboundedSender<Message>,
}

/// 频道名 → 订阅者的路由表。
///
/// 用 `Vec` 而不是 `HashMap<String, Vec<..>>`：一条订阅通常覆盖多个频道
/// （目前是一到几个），而订阅总数在千级。线性扫描 hash 比较的代价比维护
/// 多对多索引更低，也不会因为漏删某个频道而留下幽灵路由。
struct RouteTable {
    routes: Mutex<Vec<Route>>,
}

impl RouteTable {
    fn new() -> Self {
        Self {
            routes: Mutex::new(Vec::new()),
        }
    }

    fn add(&self, route: Route) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(route);
    }

    fn remove(&self, id: uuid::Uuid) {
        let mut g = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|r| r.id != id);
    }

    /// 分发一条广播。顺手清掉对端已关闭的路由——否则订阅方断开之后，
    /// 表里会永久留下一个发不出去的空壳，越积越多。
    fn dispatch(&self, msg: &Message) {
        let mut g = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|r| {
            if !r.channels.contains(&msg.channel) {
                return true;
            }
            r.tx.send(msg.clone()).is_ok()
        });
    }
}

impl Broker {
    pub fn memory(tx: tokio::sync::broadcast::Sender<Message>) -> Self {
        Self {
            inner: BrokerInner::Memory { tx },
        }
    }

    /// 建一个广播连接。`cluster` 为真时走 Cluster 客户端 + RESP3 push 通道。
    pub async fn connect(url: &str, cluster: bool) -> Result<Self> {
        if cluster {
            Self::cluster(url).await
        } else {
            Self::redis(url).await
        }
    }

    async fn redis(url: &str) -> Result<Self> {
        let client = redis::Client::open(url).map_err(|e| Error::Cache(e.to_string()))?;
        let conn = redis::aio::ConnectionManager::new(client.clone())
            .await
            .map_err(|e| Error::Cache(format!("Redis 广播连接初始化失败：{e}")))?;
        Ok(Self {
            inner: BrokerInner::Redis { client, conn },
        })
    }

    async fn cluster(url: &str) -> Result<Self> {
        let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel::<redis::PushInfo>();

        let client = redis::cluster::ClusterClientBuilder::new(vec![url])
            // RESP3 才能收到带外 push 消息；RESP2 下订阅只能在专用连接里同步读。
            .use_protocol(redis::ProtocolVersion::RESP3)
            .push_sender(push_tx)
            .build()
            .map_err(|e| Error::Cache(format!("Redis Cluster 广播客户端初始化失败：{e}")))?;

        let routes = Arc::new(RouteTable::new());

        // 分发任务。`push_rx.recv()` 返回 None 说明所有 sender 都没了
        // （客户端被 drop）——那意味着进程正在收尾，任务自然退出即可。
        {
            let routes = routes.clone();
            tokio::spawn(async move {
                while let Some(info) = push_rx.recv().await {
                    // 订阅确认、断开通知等非消息类 push 会被 `from_push_info`
                    // 返回 None，这里直接跳过。
                    let Some(msg) = redis::Msg::from_push_info(info) else {
                        continue;
                    };
                    let m = Message {
                        channel: msg.get_channel_name().to_string(),
                        payload: msg.get_payload_bytes().to_vec(),
                    };
                    if m.channel == "?" {
                        continue;
                    }
                    routes.dispatch(&m);
                }
                tracing::warn!("Cluster push 通道已关闭，广播分发任务退出");
            });
        }

        // 先建一条连接确认集群可达：否则错误会推迟到第一次订阅才暴露，
        // 而那时网关已经在对外服务了。
        let mut probe = client
            .get_async_connection()
            .await
            .map_err(|e| Error::Cache(format!("Redis Cluster 广播连接初始化失败：{e}")))?;
        let _: () = redis::cmd("PING")
            .query_async(&mut probe)
            .await
            .map_err(|e| Error::Cache(format!("Redis Cluster 广播探测失败：{e}")))?;

        tracing::info!("Redis Cluster 广播已启用（RESP3 push 通道）");
        Ok(Self {
            inner: BrokerInner::Cluster { client, routes },
        })
    }

    pub async fn publish(&self, channel: &str, payload: Vec<u8>) -> Result<usize> {
        match &self.inner {
            BrokerInner::Memory { tx } => {
                // 没有订阅者时 send 返回 Err，这不是错误：广播本来就是「可能没人听」
                let n = tx.send(Message {
                    channel: channel.to_string(),
                    payload,
                });
                Ok(n.unwrap_or(0))
            }
            BrokerInner::Redis { conn, .. } => {
                let mut c = conn.clone();
                let n: i64 = redis::cmd("PUBLISH")
                    .arg(channel)
                    .arg(payload)
                    .query_async(&mut c)
                    .await
                    .map_err(|e| Error::Cache(e.to_string()))?;
                Ok(n.max(0) as usize)
            }
            BrokerInner::Cluster { client, .. } => {
                // Cluster 里的 `PUBLISH` 会被转发到所有节点（非 sharded pub/sub
                // 的语义就是全集群广播），所以发到一个节点就够。
                let mut c = client
                    .get_async_connection()
                    .await
                    .map_err(|e| Error::Cache(e.to_string()))?;
                let n: i64 = redis::cmd("PUBLISH")
                    .arg(channel)
                    .arg(payload)
                    .query_async(&mut c)
                    .await
                    .map_err(|e| Error::Cache(e.to_string()))?;
                Ok(n.max(0) as usize)
            }
        }
    }

    /// 订阅一组频道。返回的 `Subscription` 需要由调用方放进自己的循环里。
    pub async fn subscribe(&self, channels: &[String]) -> Result<Subscription> {
        match &self.inner {
            BrokerInner::Memory { tx } => Ok(Subscription {
                inner: SubInner::Memory { rx: tx.subscribe() },
            }),
            BrokerInner::Redis { client, .. } => {
                let mut ps = client
                    .get_async_pubsub()
                    .await
                    .map_err(|e| Error::Cache(e.to_string()))?;
                for ch in channels {
                    ps.subscribe(ch)
                        .await
                        .map_err(|e| Error::Cache(e.to_string()))?;
                }
                let (_, stream) = ps.split();
                let mapped = stream.filter_map(|msg| async move {
                    let channel = msg.get_channel_name().to_string();
                    let payload = msg.get_payload_bytes().to_vec();
                    Some(Message { channel, payload })
                });
                Ok(Subscription {
                    inner: SubInner::Redis {
                        stream: mapped.boxed(),
                    },
                })
            }
            BrokerInner::Cluster { client, routes } => {
                let mut conn = client
                    .get_async_connection()
                    .await
                    .map_err(|e| Error::Cache(e.to_string()))?;
                for ch in channels {
                    // 普通 SUBSCRIBE：见模块头部关于 SSUBSCRIBE 的说明
                    conn.subscribe(ch)
                        .await
                        .map_err(|e| Error::Cache(e.to_string()))?;
                }

                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
                let id = uuid::Uuid::now_v7();
                routes.add(Route {
                    id,
                    channels: channels.iter().cloned().collect(),
                    tx,
                });

                Ok(Subscription {
                    inner: SubInner::Cluster {
                        rx,
                        // 连接必须保活：drop 它就是退订
                        _conn: conn,
                        routes: routes.clone(),
                        route_id: id,
                    },
                })
            }
        }
    }
}

pub struct Subscription {
    inner: SubInner,
}

enum SubInner {
    Memory {
        rx: tokio::sync::broadcast::Receiver<Message>,
    },
    Redis {
        stream: futures_util::stream::BoxStream<'static, Message>,
    },
    Cluster {
        rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
        /// 持有连接即持有订阅。字段名带下划线是刻意的：它不被读取，
        /// 存在只为不被提前 drop。
        _conn: redis::cluster_async::ClusterConnection,
        routes: Arc<RouteTable>,
        route_id: uuid::Uuid,
    },
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Cluster 下必须显式摘掉路由：`dispatch` 的下一次 retain 虽然也会
        // 清掉失效项，但那要等到这个频道下一条广播才发生。没有下一条广播
        // 的频道会一直挂着一个发不出去的路由。
        if let SubInner::Cluster {
            routes, route_id, ..
        } = &self.inner
        {
            routes.remove(*route_id);
        }
    }
}

impl Subscription {
    /// 取下一条消息。`None` 表示订阅已终止（连接断开或发送端全部退出）。
    /// 停止时应当重建订阅而不是空转——这是调用方的责任。
    pub async fn next(&mut self) -> Option<Message> {
        match &mut self.inner {
            SubInner::Memory { rx } => loop {
                match rx.recv().await {
                    Ok(m) => return Some(m),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        // 慢消费者。这里不能静默跳过：网关必须知道漏了消息，
                        // 靠客户端按 seq 补洞，而不是让 seq 出现无声缺口。
                        tracing::warn!(skipped = n, "广播订阅被反超，已跳过若干条消息");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            },
            SubInner::Redis { stream } => stream.next().await,
            SubInner::Cluster { rx, .. } => rx.recv().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_broker_delivers_to_all_subscribers() {
        let c = crate::Cache::connect(None, false).await.unwrap();
        let b = c.broker().await.unwrap();

        let mut s1 = b.subscribe(&["ch:1".into()]).await.unwrap();
        let mut s2 = b.subscribe(&["ch:1".into()]).await.unwrap();

        let n = b.publish("ch:1", b"hello".to_vec()).await.unwrap();
        assert_eq!(n, 2);

        let m1 = s1.next().await.unwrap();
        let m2 = s2.next().await.unwrap();
        assert_eq!(m1.channel, "ch:1");
        assert_eq!(m1.text().unwrap(), "hello");
        assert_eq!(m2.payload, b"hello");
    }

    #[tokio::test]
    async fn publish_without_subscriber_is_not_an_error() {
        let c = crate::Cache::connect(None, false).await.unwrap();
        let b = c.broker().await.unwrap();
        assert_eq!(b.publish("nobody", vec![1, 2, 3]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn message_json_roundtrip() {
        let m = Message {
            channel: "x".into(),
            payload: br#"{"seq":7}"#.to_vec(),
        };
        let v: serde_json::Value = m.json().unwrap();
        assert_eq!(v["seq"], 7);
    }

    /// Cluster 路由表的核心行为：只发给订阅了该频道的接收者。
    #[test]
    fn route_table_only_fans_out_to_matching_channels() {
        let t = RouteTable::new();
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();

        t.add(Route {
            id: uuid::Uuid::now_v7(),
            channels: ["im:fan:ch:a".to_string()].into_iter().collect(),
            tx: tx1,
        });
        t.add(Route {
            id: uuid::Uuid::now_v7(),
            channels: ["im:fan:ch:b".to_string()].into_iter().collect(),
            tx: tx2,
        });

        t.dispatch(&Message {
            channel: "im:fan:ch:a".into(),
            payload: b"x".to_vec(),
        });

        assert_eq!(rx1.try_recv().unwrap().payload, b"x");
        assert!(rx2.try_recv().is_err(), "不该收到别的频道的消息");
    }

    /// 一条订阅可以覆盖多个频道（`subscribe(&["a", "b"])`），两个都要收到。
    #[test]
    fn one_route_can_cover_several_channels() {
        let t = RouteTable::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        t.add(Route {
            id: uuid::Uuid::now_v7(),
            channels: ["a".to_string(), "b".to_string()].into_iter().collect(),
            tx,
        });

        t.dispatch(&Message {
            channel: "a".into(),
            payload: vec![1],
        });
        t.dispatch(&Message {
            channel: "b".into(),
            payload: vec![2],
        });
        assert_eq!(rx.try_recv().unwrap().payload, vec![1]);
        assert_eq!(rx.try_recv().unwrap().payload, vec![2]);
    }

    /// 接收端关闭后，路由必须在下一次分发时被清掉——否则这张表只增不减。
    #[test]
    fn closed_route_is_pruned_on_dispatch() {
        let t = RouteTable::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        t.add(Route {
            id: uuid::Uuid::now_v7(),
            channels: ["a".to_string()].into_iter().collect(),
            tx,
        });
        drop(rx);

        t.dispatch(&Message {
            channel: "a".into(),
            payload: vec![],
        });
        assert_eq!(
            t.routes.lock().unwrap().len(),
            0,
            "对端已关闭的路由必须被清掉"
        );
    }

    #[test]
    fn explicit_remove_drops_route_without_waiting_for_a_broadcast() {
        let t = RouteTable::new();
        let id = uuid::Uuid::now_v7();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        t.add(Route {
            id,
            channels: ["a".to_string()].into_iter().collect(),
            tx,
        });
        t.remove(id);
        assert_eq!(t.routes.lock().unwrap().len(), 0);
    }
}
