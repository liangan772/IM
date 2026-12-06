# 高并发底层设计

目标：单机支撑 5 万 WS 长连接、单 api 实例 8k RPS、风控决策 p99 < 2ms、消息端到端 p99 < 300ms。以下所有取舍都围绕「不出现全局锁、不出现无界队列、不出现阻塞 reactor」。

---

## 1. 容量与预算

| 指标 | 目标 | 推算依据 |
|---|---|---|
| WS 长连接（单 gateway） | 50,000 | 每连接约 16KB → 800MB + 索引 30MB |
| 消息写入（全局峰值） | 50 msg/s | 1 万 DAU × 人均 30 条/天，晚高峰 3 倍 |
| HTTP RPS（单 api，8 核） | 8,000 | 读 70% 走副本，单请求 1 次 PG 往返 |
| 风控 decide p99 | 2ms | 200 条规则 + 事实命中 LRU |
| 端到端消息 p99 | 300ms | HTTP 落库 30ms + outbox 轮询 100ms + 广播 50ms |
| 广播扇出（单消息 1 万连接） | < 50ms | 一次序列化 + 索引剪枝 + 有界队列 |

超时预算（全链路加总不得超过 HTTP 总预算 200ms）：

```
HTTP 入口 5ms（中间件） → 鉴权 1ms（JWT 无查库） → 风控 5ms
→ PG 写 30ms（p99 80ms 上限） → outbox 写 <1ms → 响应序列化 2ms
```

任何一段超过预算即视为缺陷，不是「偶发慢」。

### 已实测的部分（`cargo bench -p im-core`）

预算表里有两段是纯函数，已经量出来了。它们证明「这两段不可能是瓶颈」，
剩下的全部预算留给 IO：

| 预算段 | 预算 | 实测 | 占比 |
|---|---|---|---|
| 鉴权（权限解析，5 层） | 1ms | **2.8 ns** | 0.0003% |
| 风控（5 条规则求值） | 5ms | **243 ns** | 0.005% |
| 事实组装（`Facts::new` + 8 set） | （未单列） | 262 ns | — |
| 客户端 IP 判定 | 并入「HTTP 入口」 | 11–96 ns | 可忽略 |

数字来自开发机（Windows，默认 criterion 参数），只取数量级。但结论是稳的：
即使风控涨到 100 条规则也只是 5µs 量级，离 5ms 差三个数量级——真正的风险在 PG 事务与 Redis
往返，不在计算。

**尚未实测**：PG 写延迟、outbox 轮询间隔对端到端延迟的贡献、WS 扇出、
8k RPS 下的连接池排队。`scripts/load.sh` 可以量，但需要在目标机上跑。

---

## 2. 进程内并发模型

```rust
#[tokio::main(flavor = "multi_thread", worker_threads = physical_cores)]
```

三条铁律：

1. **reactor 线程上不做 > 100µs 的活。** 签名、PDF 渲染、Markdown 渲染、大 JSON 序列化、规则编译、图片处理全部 `spawn_blocking`。
2. **共享状态只读、且用快照替换。** 规则集、配置、权限投影、模板缓存统一 `ArcSwap<T>`，读路径无锁；写路径整体替换 `Arc`。
3. **不在 async 函数里持有 `std::sync::Mutex` 跨越 `.await`。** 需要跨 await 的共享写状态用 `tokio::sync::Mutex`（有代价）或干脆改成消息传递（actor）。

```rust
pub struct App {
    cfg:     ArcSwap<Config>,
    rules:   ArcSwap<RuleSetSnapshot>,
    perms:   ArcSwap<PermissionGraph>,
    db:      PgPool,
    cache:   fred::clients::Pool,
}
```

`ArcSwap` 比 `RwLock` 好的地方：读是 `load_full()` 一次原子读 + `Arc` 计数，不写共享缓存行；`RwLock` 在 32 核上是明确的缓存行争用点，读多时也会被 writer 拖住（除非用 `parking_lot` 的公平策略，但那也只是缓解）。

---

## 3. WS 网关分片（借鉴 Mattermost 的多 Hub）

### 3.1 结构

Mattermost 的做法：`Hub` 数量 = CPU 核数，按 `userID` 做 `maphash` 取模分片，**同一用户的所有连接必落同一 Hub**。每个 Hub 是单 goroutine 串行处理 register/unregister/broadcast，因此 Hub 内部完全无锁。

Rust 版等价物：每个 shard 是一个 `tokio::task` + actor，独占 `mpsc::Receiver`，外部只能发消息。

```rust
pub struct Shard {
    rx: mpsc::Receiver<ShardCmd>,
    conns_by_user:   HashMap<UserId, SmallVec<[ConnHandle; 4]>>,
    conns_by_channel: HashMap<ChannelId, ConnSet>,   // 自适应结构，见 3.4
    conns: HashMap<ConnId, ConnHandle>,
    count: AtomicI64,
}

pub enum ShardCmd {
    Register(ConnHandle),
    Unregister(ConnId),
    Broadcast { channel: ChannelId, frame: Frame },
    Direct { user: UserId, frame: Frame },
    Activity { conn: ConnId, at: Instant },
}

pub fn shard_for(uid: UserId, n: usize) -> usize { (xxh3(uid) as usize) % n }
```

为什么按 `user_id` 分片而不是按 `connection_id` 轮询：定向推送（`Direct`）、在线状态、同一用户的重复登录踢线，都需要「这个用户的所有连接在一处」。按连接轮询会让这三件事都退化成全局扫描。

### 3.2 每连接有界队列 + 慢连接断开

这是 Mattermost 最值得抄的一条：**队列满不是丢消息，是断开连接**。

```rust
let (tx, rx) = mpsc::channel::<Frame>(256);   // 每连接 256 帧

// 广播侧
if tx.try_send(frame).is_err() {
    // 慢连接：客户端消费不动，直接关闭，让它重连后按 seq 补拉
    close_and_remove(conn_id);   // CAS 幂等，避免重复 close
    metrics.inc("ws.slow_conn_killed");
}
```

不选另外两种方案的理由：

- **阻塞等待**：一个慢客户端就能把整个 shard 的广播线程卡住，进而影响该 shard 上所有用户。绝不可接受。
- **静默丢弃**：客户端不知道自己漏了消息，界面上少一条，用户无法感知，也不会重连。比断连更糟。

断连后客户端重连，带 `last_seq` 走补拉接口，语义闭合。代价是一次重连（~200ms），换来的是全局不被拖死。

### 3.3 一次序列化，N 次复用

```rust
let frame = Frame::encode(&event)?;   // Bytes，构建一次
for conn in targets { conn.tx.try_send(frame.clone())?; }   // Bytes clone 是引用计数
```

`Bytes`（`bytes` crate）的 clone 是 O(1) 原子自增，不是拷贝。JSON 每连接各序列化一次是常见的性能错误：1 万连接 × 2KB payload = 20GB/s 的无效内存带宽。

编码格式：WS 帧用 MessagePack（`rmp-serde`），比 JSON 小 40%，解析快 2–3 倍。调试期可用 `?format=json` 切换，生产固定 MessagePack。

### 3.4 频道连接索引的自适应结构

Mattermost 的 `connSet`：≤64 个连接用 slice 线性扫描，超过则升级为 `HashMap`。Rust 版：

```rust
pub enum ConnSet {
    Small(SmallVec<[ConnHandle; 8]>),
    Large(HashSet<ConnId>),
}
```

理由：绝大多数频道只有几个人到几十人，线性扫描 8 个指针比哈希快一个数量级；大频道用哈希避免 O(n) 退化成 O(n²)。阈值 64 在 Mattermost 实测有效，我们沿用。

遍历时倒序（`for i in (0..len).rev()`），因为广播过程中可能删元素，倒序可保证「删除只影响已访问过的位置」。

### 3.5 跨节点扇出

单机多 shard 解决节点内；跨节点靠 Redis。关键细节：**不是每个节点订阅所有频道**。

```
本地订阅引用计数 sub_refcount: HashMap<ChannelId, u32>
第一个本地成员加入  → SSUBSCRIBE ch:{cid}
最后一个本地成员离开 → 延迟 5s 后 SUNSUBSCRIBE（防抖，避免用户切频道造成订阅抖动）

收到消息 → 查 sub_refcount，为 0 则丢弃（订阅已撤但消息在途）
```

共享一个专用 pubsub 连接（Redis 要求订阅走独占连接）。Redis Cluster 下必须用 `SSUBSCRIBE`（sharded），否则一条消息会广播到所有节点。

### 3.6 心跳与死连接清理

- 服务端每 30s 发 ping，客户端 10s 内必须 pong，否则判定死连接。
- 连接表记录 `last_activity_at`，每 5 分钟扫一次，超过 5 分钟无活动直接移除（Mattermost 的 `inactiveConnReaperInterval`）。
- 用户离线判定：本地无 active 连接 **且** 跨节点连接数为 0（查 Redis `ws:node:{uid}` 的 shard 集合），否则误判离线会导致消息转推送。

### 3.7 连接数上限

Mattermost 新版本没有全局连接上限。我们不照抄这个「无上限」，加上：

- 单用户 ≤ 5 连接（超出踢最旧）
- 单 IP ≤ 50 连接
- 单 shard ≤ 12,500 连接（超过由 acceptor 拒绝并返回 503，让 LB 换节点）

理由：没有上限时，一次恶意连接风暴会把 fd 和内存吃干，进程 OOM 前没有任何缓冲。有上限至少能把「局部过载」变成「部分用户 503」。

---

## 4. HTTP 层并发

- **监听**：`SO_REUSEPORT` 多 listener（每 worker 一个），内核直接分流，避免 accept 惊群。多副本部署时由 LB 分流，二者叠加无害。
- **中间件顺序**（从外到内）：`RequestId → Trace → Timeout(200ms) → RateLimit → Auth → Handler`。超时必须在鉴权之前，否则被攻击时可以靠慢鉴权拖住连接。
- **不做同步 DB 查询在中间件里**：JWT 验签是纯 CPU（Ed25519 verify ~50µs），权限判定读 `ArcSwap<PermissionGraph>`，都不碰 IO。
- **响应体**：列表接口一律 keyset 分页；单页上限 100；`Content-Length` 由 `Bytes` 直接给，不 chunked。
- **JSON 序列化**：用 `serde_json::to_vec` 到预分配 `Vec`（复用 `&mut Vec` 缓冲），避免每请求新建 `String`。

---

## 5. PostgreSQL 并发

### 5.1 连接池容量（最容易算错的地方）

公式：

```
总连接数 = Σ(api 副本 × pool_max) + Σ(worker 副本 × pool_max) + 预留(监控/迁移 10)
必须满足 总连接数 ≤ PG max_connections × 0.8
```

示例（PG `max_connections=200`）：

```
api      4 × 12 = 48
gateway  4 ×  4 = 16   （网关只读会话/权限，池可小）
worker   2 ×  6 = 12
预留            = 12
合计 88 ≤ 160 ✓
```

常见错误：把 `pool_max` 设成 50「为了性能」。PG 是进程模型，200 个连接时上下文切换成本已明显；单机有效并发查询数在核数的 2–4 倍，多出来的连接只是在排队，还占用内存（每连接约 10MB）。

副本数 ≥ 6 或连接数吃紧时引入 **pgbouncer（transaction 模式）**，应用侧池上限可放大到 30。注意：transaction 模式不支持 session 级特性（`SET`、prepared statement 在部分版本受限），`sqlx` 需关闭 prepared statement 缓存（`statement_cache_capacity(0)`）。

### 5.2 读写分离与「读己之写」

- 写 + 「读己之写」路径走主库：发消息后立刻拉历史、发帖后立刻看详情、证书签发后立刻看状态。
- 列表、搜索、公开页走副本。
- 实现方式不是在每个 handler 里手选，而是在 extractor 上带 `read_your_writes: bool`（由「最近 5s 内有写操作」的会话标记决定，标记存 Redis，1 次 GET）。

### 5.3 热点行：`channels.last_seq`

常规方案（默认）：

```sql
UPDATE channels SET last_seq = last_seq + 1 WHERE id = $1 RETURNING last_seq;
```

同一频道内这是单行串行，PG 每秒可处理数千次此类更新（行锁 + WAL 顺序写）。50 msg/s 的全局量级完全无压力。

**不需要提前优化。** 触发条件明确：单频道持续 > 500 msg/s（大公会公告频道在赛事期间可能出现）。届时切换到**段预分配**：

```sql
-- 每 512 条取一次号段
UPDATE channels SET last_seq = last_seq + 512 WHERE id = $1 RETURNING last_seq - 512;
```

节点本地内存分配 512 个号，用完再取。代价是 **seq 出现空洞**（节点崩溃未用完的号段作废）。因此必须约定：

- 客户端只保证「按 seq 排序」，**不假设连续**；
- 未读水位用 `GREATEST(last_read_seq, new_seq)`，不用 `+1`；
- 补拉接口 `after_seq` 允许空洞，返回实际存在的行。

这个开关做成配置项，默认关闭，压测验证后再开。

### 5.4 事务与锁

| 规则 | 说明 |
|---|---|
| 事务短 | 单事务目标 < 10ms；禁止在事务内做 HTTP 调用/渲染 |
| 不加长锁 | 禁止 `SELECT ... FOR UPDATE` 在用户请求路径上锁多行 |
| 计票/结算用 `FOR UPDATE SKIP LOCKED` | 只在 worker 里，且按单行锁 |
| 迁移用 advisory lock | `pg_advisory_lock(hash)` 保证多副本只跑一次（SheQu 同做法） |
| 设 `statement_timeout` | 请求路径 3s，worker 30s；超时即杀，防雪崩 |
| 设 `idle_in_transaction_session_timeout` | 30s，防连接泄漏把库拖死 |

### 5.5 批量写入

- outbox 投递：`SELECT ... FOR UPDATE SKIP LOCKED LIMIT 200` 一次取批，投递后批量 `UPDATE ... WHERE id = ANY($1)`。
- 计数回写：Redis 每 30s 聚合，一次 `UPDATE ... FROM (VALUES ...)` 批量写。
- 事件插入：worker 内用单事务多行 `INSERT`，不是 200 个事务。

---

## 6. Redis 并发

- **连接**：`fred` 的 `Pool`，每进程 8–16 连接；`gateway` 只需 2–4（pubsub 另占 1 条独占连接）。
- **批量**：能 pipeline 的一律 pipeline（读多个 key、批量 SET）。
- **原子性**：限流、幂等、取号这类「读-改-写」必须用 Lua 脚本一次完成，不拆成多次往返（拆开就有竞态，靠 `WATCH` 重试代价更高）。
- **Cluster 兼容**：涉及多 key 的脚本必须让 key 落在同一 slot，用 hash tag：

```
ch:{cid}:hot        ch:{cid}:sub_ref
```

即 `{` 内为分片键。一个 Lua 脚本里操作的所有 key 都带同一 tag。
- **避免 big key**：热消息 ZSET 上限 200 条，每次写入 `ZREMRANGEBYRANK` 裁剪；禁止把整个成员列表塞进一个 Set。
- **禁止 `KEYS` / `FLUSHALL`**：慢查询会阻塞整个 Redis（单线程），一次 `KEYS *` 就让全站实时性归零。用 `SCAN`。

---

## 7. 背压分层

每一层都必须有界，且拒绝策略必须明确：

| 层 | 队列 | 容量 | 满了怎么办 |
|---|---|---|---|
| 连接 accept | 内核 backlog | 1024 | 内核丢弃，客户端重试 |
| HTTP 并发 | tower `load_shed` | 核数 × 64 | 返回 429 + `Retry-After` |
| WS 每连接 send | mpsc | 256 帧 | **断开该连接** |
| shard 广播 | mpsc | 4096 | 阻塞生产者（Mattermost 同策略，有 `stop` 兜底） |
| outbox 拉取 | 批量 200 | — | 自然限速 |
| 风控规则集 | 无队列 | — | 快照替换，不排队 |
| 推送/通知 | Redis Stream | 无上限但可裁剪 | 消费慢则丢弃非关键通知 |

关键：**每一层的有界队列都要有对应的指标**（当前长度、丢弃数、断连数），否则背压不可观测，等于没有。

---

## 8. 压测与容量验证

| 场景 | 工具 | 通过标准 |
|---|---|---|
| WS 连接建立 | 自写 tokio 客户端（`tokio-tungstenite`） | 5 万连接 90s 内建完，内存 < 1.2GB，无 panic |
| 广播扇出 | 1 万连接同频道，每秒 10 条 | 单条扇出 p99 < 50ms，无断连 |
| 消息写 + 拉 | `oha` / `k6` | 8k RPS，p99 < 80ms |
| 风控 | criterion + 真实规则集 | p99 < 2ms @ 200 规则 |
| 慢连接 | 注入 1% 客户端不读帧 | 只断开这 1%，其余不受影响（验证隔离性） |
| 规则热切换 | 压测中每 10s 切版本 | 零错误、零超时 |
| PG 故障 | 主库 kill | 写请求 5s 内 503，恢复后无重复消息 |

「慢连接隔离性」这条最容易被忽略也最有价值：它证明了一个坏客户端不会拖垮整个 shard。

---

## 9. Rust 特有的并发缺陷清单

上线前逐条自查，每条都是真实项目踩过的：

| 缺陷 | 症状 | 修法 |
|---|---|---|
| `Arc<Mutex<HashMap>>` 当全局索引 | 核数增加吞吐反而不涨 | 改 shard + actor，或 `ArcSwap` 只读快照 |
| `std::sync::Mutex` 跨 `.await` | 偶发全站卡死（死锁或线程饥饿） | 改 `tokio::sync::Mutex`，或缩短锁范围到不跨 await |
| `tokio::spawn` 里跑 CPU 密集 | 其他任务延迟飙高（reactor 被占） | `spawn_blocking` |
| 无界 `mpsc::unbounded_channel` | 内存缓慢上涨，最终 OOM | 全改 `channel(n)` + `try_send` |
| `block_on` 在 async 上下文 | 当前线程 panic 或永久阻塞 | 移除，改 `.await` |
| `spawn_blocking` 泛滥 | 阻塞线程池（默认 512）耗尽 | 限流 + 独立 runtime |
| 连接池 checkout 超时未设 | 池耗尽时请求无限等待 | `acquire_timeout(2s)` |
| 每请求 `Client::new()` | 连接不复用，TIME_WAIT 爆炸 | 全局单例 + 池 |
| `Bytes` 转 `Vec` 再 clone | 意外的 O(n) 拷贝 | 全程 `Bytes` |
| 时间用 `SystemTime::now()` 做超时判断 | 时钟回拨导致逻辑错乱 | 用 `Instant` 算时长 |

---

## 10. 与 Mattermost 的差异（有意为之）

| 项 | Mattermost | 本项目 | 原因 |
|---|---|---|---|
| 连接数上限 | 无 | 有（用户 5 / IP 50 / shard 1.25 万） | 无上限时恶意风暴会 OOM |
| 跨节点广播 | 上层 cluster 转发（gossip） | Redis sharded pubsub | 不引入 gossip 组件，运维面更小 |
| 消息顺序 | 依赖 `CreateAt` 毫秒时间戳，同毫秒无序 | 频道内 `seq` 严格单调 | 时间戳在并发下必然冲突 |
| 慢连接 | 断开 | 断开（同） | 已验证的最优解 |
| 序列化 | 每广播预计算 JSON 一次 | 预计算 MessagePack 一次 | 带宽与解析双优 |
| 存储层 | 多层包装（retry/cache/search/timer） | 单层 sqlx + 显式缓存 | 层数少，问题定位快；缓存按需显式加 |
