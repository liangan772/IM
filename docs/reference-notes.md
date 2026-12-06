# 参考实现笔记：Mattermost / SheQu

两份仓库的价值不同：Mattermost 给的是**高并发 IM 的工程结构**，SheQu 给的是**领域模型与运营细节**。下面只写「抄什么、怎么改、为什么不抄」——不写代码转述。

---

## 一、Mattermost（Go，IM）

### 1. 实际结构

```
server/
├─ channels/          IM 主域（app / store / web / api4）
├─ platform/          共享基础设施（services 层）
├─ public/model       DTO 与领域模型（被所有模块引用）
├─ enterprise/        商业版特性（接口在 einterfaces，空实现兜底）
└─ cmd/               命令行（mattermost 子命令）
```

关键观察：`channels/app` 是服务层（`ChannelService`、`TeamService`、`UserService`），`channels/store` 是存储层，`channels/web` 是 WebSocket 层。**接口先行**：`store.Store` 是一个大接口，实现有 `sqlstore`、`retrylayer`、`cachelayer`、`searchlayer`、`timerlayer`，层层装饰。

### 2. 抄什么

**① 多 Hub 分片，按 userID 哈希（最重要）**

```go
numberOfHubs := runtime.NumCPU()
index := maphash(userID) % len(hubs)    // 同一用户所有连接必落同一 Hub
```

Hub 内部单 goroutine 串行处理 `register` / `unregister` / `broadcast`，所以 Hub 内零锁。这是 Go 里用 actor 换锁的经典做法，Rust 里对应 `mpsc` + 单 task 消费（见并发文档 §3.1）。

要抄的是**分片维度选 userID**，不是「按连接轮询」。定向推送、在线状态、重复登录踢线，三件事都要求同一用户的连接在一起。

**② 慢连接 = 断开，不是丢消息**

```go
select {
case webConn.send <- msg:
default:                                  // send 队列满
    closeAndRemoveConn(connIndex, webConn)   // CAS 幂等，防重复 close panic
}
```

同时 `Broadcast` 入口只做入队（`broadcast` 缓冲 4096），**唯一带有缓冲的通道**，其余全无缓冲。这个不对称设计是对的：入口允许短暂堆积，出口必须立即决定。

Rust 落法：`try_send` + `close_and_remove` 里用 `AtomicBool::compare_exchange` 保证幂等。

**③ 一次序列化，N 次复用**

```go
msg = msg.PrecomputeJSON()   // 广播前算一次
```

外加 `ShouldSendEvent(msg, channelKey)` 用**预解码的 `[16]byte`** 做成员判断，避免每连接重复解析字符串 ID。Rust 落法：`Bytes` + 预解码的 `ChannelKey([u8;16])`。

**④ 连接集合自适应结构**

`connSet`：≤64 用 slice，超过升 `HashMap`。遍历倒序以支持边迭代边删。细节虽小，但直接影响扇出常数。

**⑤ 注销只置 inactive，保留索引**

```go
webConn.Active.Store(false)   // 不删除，供 resume 恢复
```

配合 `ActiveQ` / `DeadQ` 两个队列 + `seqNum`，客户端带旧 seq 重连时可以从队列补发，而不是让客户端全量重拉。跨节点还会向其他节点 `GetWSQueues` 查，因为客户端可能重连到「以前没连过的节点」。

**这一条我们可以先不做**：我们用 `seq` + HTTP 补拉已经闭环，双队列补发是「省一次 HTTP 往返」的优化。等 p99 卡在补拉上再做。

**⑥ 死连接清理**

每 5 分钟 `RemoveInactiveConnections`，阈值 5 分钟无活动。简单有效，直接抄。

**⑦ Hub panic 自愈**

```go
doRecover = func() { if !explicitStop { recover(); go doRecoverableStart() } }
```

Rust 落法：shard task 外层 `loop { match AssertUnwindSafe(fut).catch_unwind().await { ... } }`，panic 后重建 shard 状态并从 PG 重建连接索引（连接已全部断开，重建代价就是客户端重连）。

**⑧ 分层 store 的思路（不抄结构，抄位置）**

`retrylayer`（重试）/ `cachelayer`（缓存）/ `searchlayer`（全文）/ `timerlayer`（耗时统计）包在 `sqlstore` 外面。

Rust 不建这四层包装（sqlx 已经足够直接，层层 trait 会让调用栈变长、错误定位变难）。但**保留两个位置**：

- 重试：只在 `serialization failure` / `deadlock detected` 这类可重试错误上重试 2 次，写在 `db::with_retry` 一个函数里。
- 耗时统计：`tracing` span 自动覆盖，不需要装饰层。

### 3. 不抄什么

| 项 | 原因 |
|---|---|
| 无连接数上限 | 恶意连接风暴会 OOM；我们加上限（并发文档 §3.7） |
| 用 `CreateAt` 毫秒时间戳排序 | 同毫秒并发写必然乱序；我们用频道内 `seq` |
| cluster gossip 转发广播 | 多一个 gossip 组件要运维；改 Redis sharded pubsub |
| 单一大 `store.Store` 接口 | 那个接口有上百个方法，改一处牵连全部 mock；我们按聚合拆小 trait |
| MySQL / PG 双方言 | 只支持 PG，SQL 可以写 PG 特性（`ltree`、部分索引、`ON CONFLICT`） |
| `public/model` 巨型包 | 所有 DTO 塞一个包会导致全量重编译；我们按 crate 分 |

---

## 二、SheQu / 方块竞技场（Rust + PG，社区 + 公会）

### 1. 实际形态

- 前端 Next.js 15（App Router），后端已迁到 **Rust axum 0.8 + sqlx 0.8 + PostgreSQL 18**，`web/` 只做渲染，`/api/*` 反代到 `server/`。
- 后端是**单层模块**：`src/{forum,agreements,verifications,orgs,matches,groups,titles,audit,ids,errors,cache,events,state}.rs`，没有 crate 分层。
- 领域：公会（每人一个，创建者即负责人）→ 战队（**独立于公会**，不挂在公会下）→ 约战（发起 → 接受 → **锁定名单快照** → 双方提交 → 确认 / 争议 → 仲裁 → 战绩）。只有双方确认或仲裁裁定才计战绩。

### 2. 抄什么

**① 公约 + 签署 + 版本自动失效（直接对应「证书」需求）**

```sql
agreements(id pk, title, short, version, scope, summary, gate, clauses jsonb,
           active, builtin, created_at, updated_at)
signatures(agreement_id, user_id, version, signed_at, PK(agreement_id, user_id))
```

判定就是一句版本比对：

```rust
// 表里存的 version == 当前 agreement.version 才算已签
hit.as_deref() == Some(version)
```

公约升版 → 所有人自动变「未签」，旧记录保留。`gate` 字段直接写未签时的限制文案（「未签署时不能发帖、评论与上传资源」）。

这个模型很干净：**签署记录不删、只比对版本**。我们的证书子系统把它扩展成可验真的凭证（签名 + 编号 + 快照），但底层判定逻辑完全沿用。

**② 认证审批流的状态与「直接授予」双通道**

```rust
STATUSES = ["pending", "approved", "rejected", "cancelled"]
KINDS    = ["blue", "red"]          // 可申请
GRANT_KINDS = ["blue", "red", "sponsor"]  // 后台可直接授予
```

两个细节值得抄：

- 同一人同时只允许一条 `pending`（应用层检查 + 业务约束），避免刷申请。
- 管理员可以 `set_direct` **跳过申请直接授予**（官方号、合作方不会自己提申请）。我们的资质证书同样需要这条后门，但要写审计。

**③ 名单快照 = 资格冻结**

约战「接受即锁定名单」，名单外人员上场即违约。这与我们「投票权快照」「证书签发快照」是同一个模式：**在状态迁移的瞬间冻结参与集合，之后一律以快照为准**。这条思想比具体表结构更值钱。

**④ 业务 ID 带前缀**

```rust
crate::ids::next('v')   // 认证申请
crate::ids::next('c')   // 公约
```

一眼能从 ID 看出实体类型，排查问题少一次查表。我们用 `imi_` 前缀 + 类型码，思路一致。

**⑤ 错误统一出口**

`errors.rs` 是唯一出口，形如 `{ "error": "code", "message": "中文提示" }`。

我们扩展成 RFC 7807（`application/problem+json`），但保留同样的「code 稳定、message 可改」原则：前端按 `code` 分支，不解析中文。

**⑥ 迁移策略**

- `migrations/` 只增不改，`sqlx::migrate!` 编译期内嵌。
- 多副本启动由 **PG advisory lock** 保证只跑一次。

两条都直接抄（并发文档 §5.4 已写入）。

**⑦ 分层冒烟脚本**

`smoke-auth.sh`（23 条断言）/ `smoke-oauth.sh`（11）/ `smoke-admin.sh`（48）/ `smoke-content.sh`（47），各自针对一条链路。

比「一个大 e2e 脚本」好：失败时能立刻定位是哪条链路断了，且可以只跑改动相关的那一份。我们按 M1–M5 各写一份。

**⑧ 压测基线**

单机「20 并发 × 300 请求」：`/posts` 744 RPS / p95 47ms；`/auth/state` 1266 RPS / p95 35ms。

这个量级说明：**单机 + 单 PG 在万级 DAU 下完全够用**，不需要提前上分库分表。我们的容量假设（并发文档 §1）与此一致。

### 3. 不抄什么

| 项 | 原因 |
|---|---|
| 文件型 JSON 存储（`$DATA_DIR/*.json`） | 已是历史形态；并发写靠进程内串行，天然不可扩展 |
| `ILIKE '%q%'` 搜索 | 数据量上去必然慢；我们用 `tsvector` + GIN |
| 单层 `src/*.rs` 平铺 | 本项目有 IM 长连接、风控、证书，必须 crate 分层（`core` 零 IO） |
| 运行时 `sqlx::query`（不编译期校验） | 他们为了不依赖编译期 DB 连接；我们接受 `cargo sqlx prepare` 的成本换类型安全 |
| 公会「每人一个」硬限制 | 那是他们的运营规则；我们需要可配置（默认 1，认证后可多） |
| 战队独立于公会 | 他们的选择；本项目公会本身要承载频道与权限，战队若需要，作为公会内子实体 |

---

## 三、结论：两份参考各解决什么

| 问题 | 答案来源 |
|---|---|
| 5 万长连接怎么摊到多核不死锁 | Mattermost 的多 Hub 按 userID 分片 |
| 一个慢客户端会不会拖垮全场 | Mattermost 的有界队列 + 断连策略 |
| 广播时序列化几次 | Mattermost 的 `PrecomputeJSON` → 我们改 MessagePack |
| 公约升版后老签署怎么处理 | SheQu 的 version 比对（不删记录） |
| 证书怎么防伪、怎么验真 | SheQu 的快照 + 印章 → 我们加 Ed25519 与公开验真接口 |
| 资格怎么冻结、怎么防事后篡改 | SheQu 的名单快照 → 我们用于投票权/证书/名单三处 |
| 迁移怎么在多副本下只跑一次 | SheQu 的 advisory lock |
| 万级 DAU 要不要分库 | SheQu 的压测基线说明不需要 |

**两份仓库都没有的部分**（我们得自己设计，也是本方案的主要增量）：

1. **风控规则引擎**——Mattermost 没有通用风控；SheQu 只有零散校验。规则 AST + 编译 + 快照热更新 + 回放这套要自建。
2. **消息 `seq` 强序与补拉**——Mattermost 靠时间戳，SheQu 无 IM。这是本项目 IM 正确性的地基。
3. **outbox 跨模块一致性**——两份仓库都没到「多消费者 + 至少一次 + 幂等」的复杂度。
4. **证书的密码学验真**——SheQu 的证书是「页面 + 印章」，没有离线可验证的签名。
