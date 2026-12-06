# IM + 社区 + 公会 + 风控规则引擎 —— 架构方案 v0.2

技术栈：Rust / PostgreSQL 16 / Redis 7
文档日期：2026-12-06（v0.2 修订）

**v0.2 相对 v0.1 的变更**

| 项 | v0.1 | v0.2 |
|---|---|---|
| 决策系统 | 提案 → 投票 → 计票 → 固化 | **风控规则引擎**：事实 → 规则集打分 → 裁决 → 动作（详见 `risk-engine.md`） |
| 公会系统 | 角色 / 权限 / 审计 | 增加**证书子系统**：章程 / 职务 / 资质三类，可验真、可吊销、可导出（详见 `guild-certificate.md`） |
| 并发 | 未成章 | 新增独立章节与文档，明确分片、背压、连接上限、热点行策略（详见 `concurrency.md`） |
| IM 参考 | 无 | 参照 Mattermost 的 Hub 分片与慢连接策略（详见 `reference-notes.md`） |
| 社区/公会参考 | 无 | 参照 SheQu 的公会 / 公约 / 名单快照模型（详见 `reference-notes.md`） |

议事表决流程本期不做。若将来需要，作为独立模块另立，不复用风控引擎。

---

## 1. 范围与假设

### 1.1 功能范围

| 模块 | 核心能力 |
|---|---|
| IM 频道聊天 | 频道/私聊、消息收发、历史回溯、已读未读、在线状态、@提及、撤回编辑 |
| 社区发帖 | 社区分区、帖子/评论（树形）、点赞收藏、时间线与热榜、全文检索、附件 |
| 公会系统 | 公会创建解散、成员与自定义角色、权限分级、邀请申请、上限、操作审计、**证书** |
| 风控规则引擎 | 事实采集、规则集打分、五档裁决、热更新、灰度影子、可解释、可回放 |

### 1.2 「决策系统」的口径

按**风控规则引擎**实现，作用于：发帖 / 评论 / 私信 / 建公会 / 入会 / 证书申请 / 约战名单 / 登录注册。

关键不同于「规则引擎服务」的选型：**进程内库，不是独立服务**。风控在同步链路上，预算只有 5ms，跨进程 RTT 吃掉一半。规则集是只读快照，进程内访问在 100µs 量级。拆分条件写在 `risk-engine.md` §1（规则 > 5000 条，或需跨语言复用）。

### 1.3 规模假设

单库单主即可支撑，无需分片：

- 注册用户 10 万，DAU 1 万
- 峰值 WS 长连接 2 万（单机上限 5 万，留 2.5 倍余量）
- 峰值消息写入 50 条/秒，日均 200 万条
- 帖子日增 5000，评论日增 5 万
- 风控决策 500 万次/天，峰值 200 QPS

参考 SheQu 的压测基线（单机 20 并发 × 300 请求：列表 744 RPS / p95 47ms），这个量级下单机 + 单 PG 有大量余量。

### 1.4 术语统一

| 术语 | 含义 | 不使用 |
|---|---|---|
| `seq` | 频道内消息序号，单调递增，允许空洞 | offset、索引 |
| 快照（snapshot） | 状态迁移瞬间冻结的只读数据副本 | 副本、缓存 |
| 裁决（Verdict） | 风控输出的结论对象 | 结果、判断 |
| 规则集（ruleset） | 一组已编译规则 + 阈值，带版本号 | 规则库 |
| 证书（certificate） | 带签名、可验真的凭证实体 | 证明、凭证文件 |
| 投影（projection） | 为热路径准备的物化只读视图 | 冗余表 |

---

## 2. 总体架构

### 2.1 形态：模块化单体，三进程

不上微服务。公会成员变更、频道权限、消息写入、证书签发这些操作需要跨表事务；拆服务就得引入 Saga，成本高于收益。隔离靠 crate 边界（见 §15）。

唯一提前拆的是 WS 网关：连接数吃内存和 fd，业务写吃 CPU 和 DB 连接，伸缩曲线不同。

```
                    ┌──────────────────────────────┐
   Client ──HTTPS──▶│  api     (axum, 无状态 N 副本) │──┐
   Client ──WSS────▶│  gateway (WS, 无状态 N 副本)   │──┤
                    └──────────────────────────────┘  │
                                                      ├──▶ PostgreSQL（主 + 只读副本）
                    ┌──────────────────────────────┐  │
                    │  worker (outbox relay /       │──┤
                    │   风控规则发布 / 证书过期 /    │  └──▶ Redis（缓存 / presence /
                    │   计数回写 / 对账)            │        限流 / 扇出）
                    └──────────────────────────────┘
```

风控引擎作为库**同时存在于 api 与 worker**：api 在请求路径同步调用，worker 做规则回放与发布。

### 2.2 一条消息的完整链路

**上行走 HTTP，下行走 WS。** 不做 WS 双向。

```
1. POST /v1/channels/{cid}/messages   Header: Idempotency-Key
2. api：BEGIN
     UPDATE channels SET last_seq = last_seq + 1 WHERE id=$1 RETURNING last_seq
     INSERT messages(..., seq) / INSERT outbox(...) / INSERT risk_decisions(...)
   COMMIT → { id, seq, created_at }
3. worker 轮询 outbox → Redis sharded pubsub `ch:{cid}`
4. gateway 收到 → 查本地 shard 的频道索引 → try_send 到各连接
5. 客户端按 seq 去重、排序、落本地
```

为什么上行不走 WS：WS 上行没有请求-响应确认，断线时无法判断「写没写进去」，重试必然重复。HTTP 有状态码、幂等键、超时语义，重试逻辑现成。下行只推送，丢了走补拉，链路单向。

### 2.3 顺序与投递

- **顺序**：`seq` 由 `channels.last_seq` 在写事务内原子自增，单频道严格单调。跨事务的提交顺序可能与 seq 顺序不一致，因此客户端**按 seq 排序**，补拉带 lookback 窗口（见 `concurrency.md` §5.3）。
- **投递**：至少一次。客户端用 `seq` 去重。
- **补拉**：`GET /channels/{cid}/messages?after_seq=N`，keyset 分页。
- **不丢**：先落 PG 再发事件（outbox）。Redis 挂只影响实时性。

---

## 3. 技术选型

### 3.1 核心 crate

| 用途 | 选型 | 说明 |
|---|---|---|
| 异步运行时 | `tokio` 1.x | multi_thread，worker_threads = 物理核 |
| HTTP | `axum` 0.8 + `tower` / `tower-http` | 中间件生态完整 |
| WS | `axum::extract::ws` | 不引额外 tungstenite 版本冲突 |
| 数据库 | `sqlx` 0.8（postgres, rustls） | 编译期校验，`cargo sqlx prepare` 进 CI |
| 迁移 | `sqlx-cli` + `migrations/` | 只增不改，advisory lock 保证只跑一次 |
| Redis | `fred` 10.x | 支持 Cluster / Sentinel / sharded pubsub |
| 无锁快照 | `arc-swap` | 规则集、配置、权限图 |
| 序列化 | `serde` + `rmp-serde`（WS 帧）/ `serde_json`（API） | MessagePack 省 40% 带宽 |
| 规范化 JSON | `serde_jcs`（RFC 8785） | 证书签名前的确定性序列化 |
| 签名 | `ed25519-dalek` | 证书签名与验签 |
| 哈希 | `xxh3`（`xxhash-rust`） / `ahash` | 分片、灰度、指纹 |
| ID | 自实现 Snowflake + Base32 | 前缀 + 校验位，人可读 |
| 鉴权 | `jsonwebtoken`（EdDSA）+ `argon2` | access 15min / refresh 30d |
| 配置 | `figment` + `dotenvy` | 三层合并 |
| 可观测 | `tracing` + `opentelemetry-otlp` | 统一 OTLP |
| 错误 | `thiserror`（库）+ `anyhow`（bin） | API 输出 RFC 7807 |
| 校验 | `garde` | |
| 文本 | `ammonia` / `pulldown-cmark` / `aho-corasick` | 净化 / Markdown / 敏感词 |
| 渲染 | `resvg` + `printpdf` | 证书 SVG → PDF，须 `spawn_blocking` |
| 正则 | `regex`（`size_limit` 限制） | 风控规则白名单算子 |
| 限流 | `tower_governor`（单机）+ Redis 令牌桶（集群） | 双层 |
| 测试 | `sqlx::test` + `testcontainers` + `rstest` + `criterion` | 每个测试独立 PG 库 |
| API 文档 | `utoipa` + `utoipa-swagger-ui` | 仅 dev |

### 3.2 明确不用

- **ORM（SeaORM/Diesel）**：sqlx 手写 SQL + newtype 包基础类型（`ChannelId(Uuid)`），避免参数串位。
- **Kafka / NATS**：outbox + Redis pubsub 覆盖 50 msg/s。需要多消费者组重放时再上。
- **Elasticsearch**：先 `tsvector` + GIN（中文 `zhparser`），检索质量不够再换 Meilisearch。
- **gRPC**：单体内部无跨进程调用；对外 REST + OpenAPI 足够。
- **GraphQL**：实时订阅已在 WS，价值重叠。
- **通用表达式解析器（evalexpr / rhai）**：风控规则必须编译成指令流，运行时解析字符串既有注入面又有开销（见 `risk-engine.md` §3）。

---

## 4. 数据模型

### 4.1 通用约定

- 主键 `uuid v7`（时间有序，B-tree 友好）；消息表用 `bigint` + `seq` 双键。
- 全部 `created_at timestamptz`；可变表带 `updated_at`。
- 软删除统一 `deleted_at`，部分索引 `WHERE deleted_at IS NULL`。
- 枚举用 `TEXT + CHECK` + Rust `enum`（PG 原生 ENUM 改值麻烦）。
- 所有外键显式 `ON DELETE`，不留默认 RESTRICT。
- **时间存储 `timestamptz`，API 出口一律毫秒整数**（沿用 SheQu 约定，前后端一致）。

### 4.2 表清单

**身份**

```sql
users(id uuid pk, handle citext unique, email citext unique, password_hash,
      display_name, avatar_key, status, created_at, deleted_at)
user_sessions(id uuid pk, user_id, refresh_hash, ua, ip inet, expires_at, revoked_at)
```

**IM**

```sql
channels(id uuid pk, guild_id uuid null, kind text, name, topic,
         last_seq bigint not null default 0, created_at, deleted_at)
channel_members(channel_id, user_id, last_read_seq, muted_until, joined_at,
                pk(channel_id, user_id))
messages(id bigint identity, channel_id, seq bigint, sender_id, kind,
         content jsonb, reply_to bigint null, client_msg_id uuid,
         created_at, edited_at, deleted_at,
         unique(channel_id, seq), unique(channel_id, client_msg_id))
  PARTITION BY HASH (channel_id)
```

`content` 存结构化 blocks 而非字符串：天然免疫 HTML 注入，卡片/表情/提及统一表达，服务端可按 block 类型审核。

**公会**

```sql
guilds(id uuid pk, slug citext unique, name, owner_id, icon_key,
       member_count int default 0, max_members int default 500,
       level text, created_at, deleted_at)
guild_roles(id uuid pk, guild_id, name, color int, permissions bigint,
            position int, is_default bool)
guild_members(guild_id, user_id, nick, role_ids uuid[], joined_at,
              pk(guild_id, user_id))
guild_invites(code text pk, guild_id, inviter_id, max_uses, uses, expires_at)
guild_bans(guild_id, user_id, reason, banned_by, until, pk(guild_id, user_id))
guild_audit_logs(id bigint, guild_id, actor_id, action, target_type,
                 target_id, diff jsonb, ip inet, created_at)
channel_overwrites(channel_id, target_type, target_id, allow u64, deny u64)
```

**证书与公约**（详见 `guild-certificate.md`）

```sql
agreements(id text pk, title, short, version, scope, summary, gate text,
           clauses jsonb, active bool, builtin bool, created_at, updated_at)
signatures(agreement_id, user_id, version, signed_at,
           pk(agreement_id, user_id))

cert_templates(id uuid pk, kind, name, version, title_tpl, body_tpl,
               layout jsonb, seal_key, active)
certificates(id uuid pk, code text unique, kind, template_id,
             guild_id uuid null, holder_user_id uuid null,
             status text, snapshot jsonb, issued_at, expires_at,
             revoked_at, revoke_reason, revoked_by, superseded_by,
             signature text, key_id text, payload_sha256 text)
certificate_events(id bigint, cert_id, from_status, to_status, actor_id, reason, at)
cert_projection(guild_id, holder_user_id, kind, active bool, valid_until,
                pk(guild_id, holder_user_id, kind))
cert_verify_log(id bigint, code, ip inet, ua, result, at)
```

**社区**

```sql
communities(id uuid pk, slug, name, description, owner_id, visibility, created_at)
posts(id uuid pk, community_id, author_id, title, body_md, body_html,
      status text, like_count, comment_count, hot_score,
      pinned bool, created_at, deleted_at)
comments(id uuid pk, post_id, author_id, parent_id, path ltree,
         body_md, like_count, created_at, deleted_at)
reactions(target_type, target_id, user_id, kind, created_at,
          pk(target_type, target_id, user_id, kind))
tags(id, slug unique, name), post_tags(post_id, tag_id)
bookmarks(user_id, post_id, created_at, pk(user_id, post_id))
```

**风控**（详见 `risk-engine.md` §7）

```sql
risk_facts(id smallint pk, name text unique, ty, source, description, active)
risk_rules(id uuid pk, scope, key citext, priority int, version int,
           expr jsonb, score int, reason text, hard_deny bool, stop bool,
           canary_pct int, enabled bool, requires text[], updated_by, updated_at,
           unique(scope, key, version))
risk_rulesets(version bigserial, rule_keys text[], thresholds jsonb,
              diff jsonb, published_by, published_at, note)
risk_decisions(id bigint identity, trace_id uuid, subject_type, subject_id,
               action, facts jsonb, hits jsonb, score, decision,
               ruleset_version bigint, latency_us int, created_at)
  PARTITION BY RANGE (created_at)   -- 月度，热 30 天
```

**事件**

```sql
outbox(id bigint identity, aggregate text, aggregate_id uuid, event_type,
       payload jsonb, created_at, published_at)
processed_events(event_id uuid, consumer text, processed_at,
                 pk(event_id, consumer))
```

### 4.3 索引要点

```sql
CREATE INDEX ON messages (channel_id, seq DESC) WHERE deleted_at IS NULL;
CREATE INDEX ON posts (community_id, created_at DESC) WHERE status='published';
CREATE INDEX ON posts USING gin (to_tsvector('simple', title || ' ' || body_md));
CREATE INDEX ON posts (hot_score DESC) WHERE status='published';
CREATE INDEX ON certificates (code);                       -- 验真
CREATE UNIQUE INDEX ON certificates (guild_id, holder_user_id, kind)
  WHERE status='issued' AND kind <> 'charter';
CREATE INDEX ON risk_decisions (action, created_at);
CREATE INDEX ON risk_decisions (decision) WHERE decision IN ('Deny','Review');
```

---

## 5. Redis 用途

**原则：Redis 不放唯一真相。** 全丢只降级不丢数据。

| 用途 | Key 模式 | 类型 / TTL | 失效影响 |
|---|---|---|---|
| 在线状态 | `v1:presence:{uid}` | String, 45s | 在线列表暂时为空 |
| 节点路由 | `v1:ws:node:{uid}` | Set, 45s | 定向推送降级为广播 |
| 限流 | `v1:rl:{scope}:{id}:{win}` | String, TTL=win | 限流放宽（本地兜底） |
| 幂等 | `v1:idem:{uid}:{key}` | String, 24h | 靠 DB 唯一约束兜底 |
| 热消息 | `v1:ch:{cid}:hot` | ZSET 200 条 | 回落 PG |
| 频道订阅引用 | `v1:ch:{cid}:subref` | Hash（按节点） | 节点重连后重建 |
| 热榜 | `v1:hot:{cid}:{period}` | ZSET, 5min | 回落 PG 排序 |
| 风控速率 | `v1:rate:{uid}:{action}:{win}` | ZSET / Lua 滑窗 | 速率规则按 `requires` 跳过 |

Cluster 下所有多 key 操作必须带 hash tag（`ch:{cid}`），Pub/Sub 用 `SSUBSCRIBE`。

---

## 6. 模块设计

### 6.1 身份与鉴权

- `argon2id` 哈希；access(EdDSA, 15min) + refresh(随机串, 30d, 存 hash)。
- refresh 轮换，重放则吊销整条链。
- `AuthUser` extractor：验签注入 `user_id`，不查库。
- 公会权限不进 JWT（会变大、无法实时失效），按需查（带 60s 本地 LRU）。

### 6.2 IM 频道

- 订阅：连接建立时上报频道列表，网关按 shard 维护 `conns_by_channel` 索引；成员变更走增量订阅/退订。
- 大频道（≥500 成员）：只广播 `{channel_id, seq}`，网关按需从 `ch:{cid}:hot` 或 PG 拉消息体。
- 已读：`channel_members.last_read_seq` upsert（`GREATEST` 不回退）。
- 撤回编辑：不删行，写 `deleted_at` / `edited_at`，同事务发 outbox。
- @提及：写入时解析并落 `message_mentions`，驱动通知；不在读时解析。
- 并发细节全部见 `concurrency.md` §3。

### 6.3 公会

- 创建配额：`users.guild_created_count` + Redis 冷却；默认每人 1 个（可配置，认证后放宽）。
- 成员上限：`SELECT ... FOR UPDATE` 锁公会行再校验 `member_count`，防并发超员；计数同事务更新 + 每日对账。
- 角色：`role_ids uuid[]` + GIN；权限判定纯函数（§9）。
- 审计：管理操作强制写 `guild_audit_logs`，append-only。
- 解散：软删 + `guild.dissolved` 事件，worker 归档消息、撤销邀请、吊销全部证书、通知成员。

### 6.4 社区

- Feed 两阶段：首期纯 pull（`community_id, created_at DESC` + 热榜缓存 5min）；关注流起来后推拉结合（粉丝 <1 万 fan-out-on-write，大 V 拉取合并）。
- 热度（Hacker News 式，纯函数）：

```rust
pub fn hot_score(likes: i64, comments: i64, created: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    let age_h = (now - created).num_minutes() as f64 / 60.0;
    let s = (likes as f64 + 1.0).ln() * 0.8 + (comments as f64 + 1.0).ln() * 1.2;
    (s - 1.0) / (age_h + 2.0).powf(1.8)
}
```

- 计数：物化列 + Redis 增量，30s 批量回写，每日对账。
- 内容安全：Markdown 存原文，渲染时 `pulldown-cmark → ammonia` 净化存 `body_html`。
- 发帖必须过风控（6.5）：`Review` 写 `status='pending'`（作者可见、他人 404）。

### 6.5 风控规则引擎（摘要，详见 `risk-engine.md`）

**链路**：`Facts → 编译规则集（ArcSwap 快照）→ 逐条求值累分 → 阈值聚合 → Verdict`。

四个决定性的设计点：

1. **规则编译成扁平指令流**，字段名在加载时解析为 `FieldId` 槽位，运行时一次数组索引。不做运行时字符串表达式求值。
2. **规则集是不可变快照**，`ArcSwap` 原子替换。编译失败保留旧快照（绝不切换到空规则集——空集等于全员放行）。
3. **`requires` 声明依赖字段，缺失则整条跳过**。不把「缺字段」当 0 处理：Redis 挂时速率字段归 0 会让风控静默失效。
4. **五档裁决** `Allow / Observe / Challenge / Review / Deny`。`Observe` 是规则上线的默认档，先观察再拦截。

规则变更必须先跑回放（历史样本 + 误伤集 + 攻击集），diff 报告随版本留存。

### 6.6 公会证书（摘要，详见 `guild-certificate.md`）

三类证书共用一张表：`charter`（公约签署）/ `office`（职务）/ `qualification`（资质）。

四个决定性的设计点：

1. **快照冻结**：签发时把展示数据全量写进 `snapshot`，之后改名换人不影响已发证书。
2. **Ed25519 签名 + RFC 8785 规范化**，公开 `/v/{code}` 验真，支持离线公钥校验。
3. **版本比对即失效**：公约升版、职务卸任、资质到期 → 旧证书转 `superseded`，不删记录。
4. **gate 判定纯函数**读 `cert_projection` 物化表：未持有效证书不能发起约战 / 锁名单 / 管理频道。

---

## 7. 并发模型（摘要，详见 `concurrency.md`）

| 决策 | 内容 | 依据 |
|---|---|---|
| reactor 不吃重活 | 签名/渲染/规则编译一律 `spawn_blocking` | 单任务阻塞会拖慢整核上所有请求 |
| 共享状态只读快照 | `ArcSwap<T>` 替换，读路径无锁 | 避免 `RwLock` 缓存行争用 |
| WS 网关分片 | shard 数 = 核数，按 `user_id` 哈希；shard 内单 task actor 无锁 | Mattermost 多 Hub 实践 |
| 慢连接处理 | 每连接 `mpsc(256)`，`try_send` 失败即断连 | 阻塞会拖死 shard，静默丢弃用户无感 |
| 广播序列化 | `Bytes` 一次编码，N 次引用计数 clone | 每连接各序列化 = 无效内存带宽 |
| 连接上限 | 用户 5 / IP 50 / shard 1.25 万 | 无上限时连接风暴直接 OOM |
| PG 池容量 | 按公式算，总数 ≤ `max_connections × 0.8` | 超额连接只是排队 + 吃内存 |
| 热点行 | `last_seq` 单行自增；>500 msg/s 才切段预分配（允许空洞） | 提前优化会引入不必要复杂度 |
| 背压 | 每层有界 + 明确拒绝策略 + 对应指标 | 无界队列 = 缓慢 OOM |

压测目标：单 gateway 5 万连接（内存 <1.2GB）、单 api 8k RPS、广播扇出 1 万连接 p99 <50ms、慢连接隔离性（1% 客户端不读帧只断这 1%）。

---

## 8. 一致性与可靠性

### 8.1 Outbox

```
业务事务：INSERT 业务表 + INSERT outbox + INSERT risk_decisions
worker：SELECT ... FOR UPDATE SKIP LOCKED LIMIT 200 → 投递 → 批量 UPDATE published_at
```

至少一次投递，消费者幂等（`processed_events` 或 Redis SETNX + DB 兜底）。

### 8.2 幂等键

| 场景 | 幂等键 | 兜底 |
|---|---|---|
| 发消息 | `(channel_id, client_msg_id)` | DB 唯一约束 |
| 发帖/评论 | `Idempotency-Key` | 同表唯一 |
| 证书签发 | `(guild,holder,kind)` 部分唯一索引 | DB 约束 |
| 风控规则发布 | `rulesets.version` 单调 | 版本比对拒绝旧版 |
| 事件消费 | `(event_id, consumer)` | 幂等表 |

### 8.3 明确放弃的一致性

- 未读数近似（被删消息不回补）
- 点赞/评论数最终一致（秒级）
- 在线状态租约式近似（≤45s）
- 关注流最终一致（秒级）
- 证书投影表最终一致（事件驱动，每日对账）

全部写进 API 文档，避免前端当强一致用。

---

## 9. 权限模型

三层：系统角色 → 公会角色（`u64` 位图）→ 频道覆盖（allow/deny）。

```rust
pub fn resolve(ctx: &PermCtx) -> Permissions {
    if ctx.is_owner { return Permissions::all(); }
    let mut p = Permissions::empty();
    if let Some(r) = ctx.everyone_role { p |= r.permissions; }
    for r in ctx.member_roles { p |= r.permissions; }
    for ow in ctx.overwrites_for_roles  { p = (p & !ow.deny) | ow.allow; }
    for ow in ctx.overwrites_for_member { p = (p & !ow.deny) | ow.allow; }
    if p.contains(Permissions::ADMINISTRATOR) { return Permissions::all(); }
    p
}
```

纯函数、无 IO、参数化单测：owner 短路、admin 短路、deny 优先于 allow（同层）、成员覆盖优先于角色覆盖。

在此之上叠一层**证书 gate**（`guild-certificate.md` §8）：

```rust
pub fn can(p: &CertProjection, gate: Gate, now: Timestamp) -> bool
```

两类判定相互独立：权限管「你在这个公会能不能做」，gate 管「你有没有资格做」（平台级前置条件）。混在一起会导致权限模型难以推理。

---

## 10. 安全与风控联动

- **传输**：全站 TLS，WS 仅 `wss`。
- **WS 握手**：一次性 ticket（`POST /ws-ticket`，30s 有效），不把长期 token 放 URL 进日志。
- **限流**：边缘 IP 100 req/s；用户读 30/s、写 5/s；发消息 3/s 且 20/10s 突发。
- **内容安全**：`aho-corasick` 敏感词前置（微秒级）+ 风控引擎打分 + 图片异步审核。
- **证书**：Ed25519 私钥走 KMS，`key_id` 轮换；验真接口独立限流（防扫号）。
- **审计**：公会管理、证书状态变更、风控规则发布、权限变更，全部 append-only + IP/UA。
- **密钥**：不入库不入代码；`SESSION_SECRET` 迁移期间不得重新生成（会让全体掉线，SheQu 的教训）。

---

## 11. 可观测性与 SLO

| 指标 | 目标 | 告警阈值 |
|---|---|---|
| 消息端到端 p99 | <300ms | >800ms 持续 3min |
| HTTP p99 | <200ms | >500ms 持续 3min |
| WS 重连率 | <2%/小时 | >8% |
| outbox lag | <2s | >30s |
| 风控 decide p99 | <2ms | >10ms |
| 风控规则编译失败 | 0 | 任意一次即告警 |
| 慢连接断连数 | <0.5%/小时 | >5% |
| 证书验签失败 | 0 | 任意一次即 P1 |
| 对账一致率 | 100% | 任意不一致即 P1 |

追踪：`trace_id` 贯穿 HTTP → 风控决策 → outbox → WS 帧。日志结构化 JSON，敏感字段脱敏。

每日巡检：公会计数对账、点赞数对账、证书投影对账、风控抽样回放、outbox/幂等键清理。

---

## 12. 部署与扩展

**开发**：`docker-compose`（postgres:16 / redis:7 / minio / mailhog）；`cargo watch -x run --bin api`。

**生产**：
- `api` Deployment（HPA 按 CPU）
- `gateway` Deployment（HPA 按连接数，自定义指标；`SO_REUSEPORT`）
- `worker` 2 副本（`SKIP LOCKED` 保证安全）
- PG：主 + 1 只读副本；连接数 ≥6 副本时加 pgbouncer（transaction 模式，需关 sqlx prepared statement 缓存）
- Redis：Sentinel 起步，连接/内存吃紧上 Cluster（sharded pubsub）
- 迁移：CI 跑 staging，生产独立 job；必须向后兼容（先加列后删列，两次发布）

**扩展触发条件（不提前做）**

| 瓶颈 | 信号 | 动作 |
|---|---|---|
| WS 连接 | 单节点 >4 万 | gateway 扩容 + 按频道订阅分片 |
| 消息表 | 单分区 >5000 万行 | 二级 range 分区 + 冷数据归档 |
| 读压力 | 副本 CPU >70% | 加副本 + 时间线缓存 |
| 检索 | PG 全文 p99 >300ms | 切 Meilisearch |
| 风控 | 规则 >5000 条或需跨语言 | 拆独立服务（接口已在 `risk-engine.md` §1 预留） |
| 跨服务消费 | 需 3 个以上消费组 | 上 NATS JetStream，outbox 作生产者 |

---

## 13. 迭代里程碑

| 阶段 | 内容 | 验收标准 |
|---|---|---|
| **M0 地基** | workspace、配置、tracing、错误体、迁移、CI、compose | `/healthz` 200，CI 绿（fmt/clippy/test） |
| **M1 身份** | 注册登录刷新、JWT、限流、`/v1/me` | 1000 并发登录 p99 <100ms |
| **M2 IM** | 频道 CRUD、发消息（seq + 幂等）、WS 网关分片、补拉、已读、presence | 两端实时互通；断网 30s 重连不丢不重；5 万连接压测通过；慢连接隔离性验证 |
| **M3 公会 + 证书** | 公会/角色/权限纯函数、成员管理、公约签署、三类证书签发/验真/吊销、渲染导出 | 权限组合测试全绿；100 并发入会不超员；证书验签与编号校验 1000 例全过；渲染幂等 |
| **M4 社区** | 社区/帖子/评论树/点赞/时间线/热榜/净化 | 1 万帖子列表 p99 <150ms；XSS 用例全部净化 |
| **M5 风控引擎** | 事实采集、规则编译、快照热更新、五档裁决、灰度影子、回放、首批 30 条规则 | decide p99 <2ms @200 规则；规则热切换零错误；回放一致率 100%；误伤集零新增 Deny |
| **M6 运营化** | 全文检索、通知、举报、对账任务、OTLP、压测报告 | SLO 全项达标，告警可触发 |

M1 → M2 硬依赖。M3 与 M4 可并行。M5 依赖 M2/M3/M4 提供事实源，但**规则编译与回放框架可在 M2 后独立开发**，不必等业务齐全。

---

## 14. 主要风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 风控规则误伤 | 正常用户发不出内容，投诉激增 | `Observe` 默认档 + 回放误伤集 + 灰度 canary + diff 报告 |
| 风控静默失效 | Redis 挂后速率字段归 0，规则全不命中 | `requires` 缺字段即跳过（不是当 0）+ 缺字段率监控 |
| 空规则集上线 | 全员放行，形同无风控 | 编译失败保留旧快照；空集直接拒绝发布 |
| 证书私钥泄露 | 可伪造任意证书 | KMS 托管 + `key_id` 轮换 + 吊销清单；泄露后轮换并公示 |
| 证书快照未冻结 | 改名后历史证书显示新名称，等同伪造文书 | snapshot 自包含，渲染不回查业务表 |
| 慢连接拖垮广播 | 一个客户端影响一整个 shard | 有界队列 + 断连（并发文档 §3.2） |
| 广播重复序列化 | 扇出时内存带宽打满 | `Bytes` 一次编码 + 引用计数 clone |
| `last_seq` 热点 | 极端频道写延迟上升 | 段预分配开关（默认关），允许空洞 |
| 权限判定写错 | 越权读取/发言 | 纯函数 + 参数化单测 + gate 与权限分离 |
| 迁移多副本重复执行 | 建表冲突、启动失败 | advisory lock（SheQu 做法） |

---

## 15. 代码结构

```
im/
├── Cargo.toml                     # [workspace]
├── migrations/                    # 只增不改
├── docs/
│   ├── architecture-plan.md       # 本文
│   ├── risk-engine.md
│   ├── guild-certificate.md
│   ├── concurrency.md
│   └── reference-notes.md
├── crates/
│   ├── core/                      # 纯领域逻辑，零 IO
│   │   ├── perm.rs                # 权限判定
│   │   ├── gate.rs                # 证书 gate
│   │   ├── score.rs               # 热度算法
│   │   └── risk/                  # 规则 AST、编译、聚合（纯函数）
│   ├── risk/                      # 引擎外壳：ArcSwap 快照、事实采集、发布
│   ├── cert/                      # 证书签发、验签、渲染
│   ├── db/                        # sqlx 仓储、事务、迁移
│   ├── cache/                     # fred 封装、限流、presence、锁
│   ├── events/                    # outbox、消费者框架
│   ├── api/                       # axum 路由、extractor、错误映射、OpenAPI
│   ├── gateway/                   # WS shard、连接索引、帧编解码
│   ├── worker/                    # relay、规则发布、证书过期、对账
│   └── shared/                    # 配置、tracing、id、时间、Result 别名
└── bin/
    ├── api.rs
    ├── gateway.rs
    └── worker.rs
```

依赖方向强制单向：`api/gateway/worker → risk/cert/events/db/cache → core`；`core` 不依赖任何 IO crate。CI 用 `cargo-deny` + 自定义脚本校验依赖图，防止 `core` 被污染——这是「纯逻辑可测」的唯一保障。

---

## 16. 文档索引

| 文档 | 内容 | 什么时候读 |
|---|---|---|
| `architecture-plan.md` | 总体架构、数据模型、模块摘要、里程碑 | 先读这个 |
| `risk-engine.md` | 规则 AST、编译、快照热更新、回放、降级 | 做风控、调规则、排查误伤 |
| `guild-certificate.md` | 三类证书、编号、签名、验真、gate、渲染 | 做公会、证书、权限 |
| `concurrency.md` | 分片、背压、连接上限、PG/Redis 并发、压测 | 做网关、优化延迟、压测前 |
| `reference-notes.md` | Mattermost / SheQu 抄什么不抄什么 | 动手前对齐取舍 |

**实现起点**：打通「一条消息从 HTTP 进、从 WS 出、断线能补齐」，再叠公会与证书，最后接风控。心脏跳起来之后，其余都是在这套骨架上加表、加状态机、加纯函数。
