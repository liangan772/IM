# IM

Rust 后端：IM 频道聊天 + 社区发帖 + 公会（含证书）+ 风控规则引擎。
PostgreSQL 存真相，Redis 存可重建状态，WS 只负责下行广播。

业务前端（TypeScript 客户端）尚未开始。仓库里唯一的页面是运营控制台
`http://localhost:8080/admin/`——它是编译进 `im-api` 二进制的一张单页，
用来封禁用户、归档频道、下架帖子、看审计与实时指标，不是 IM 客户端。

---

## 五分钟跑起来

```bash
# 1) 依赖
docker compose up -d          # postgres 16 / redis 7 / minio

# 2) 环境
cp .env.example .env

# 3) 三个进程（各占一个终端）
cargo run -p im-api           # :8080  HTTP 写路径，含自动迁移
cargo run -p im-gateway       # :8081  WS 读路径
cargo run -p im-worker        # 无端口  outbox 投递 + 定时维护

# 4) 端到端冒烟（需要 curl、jq）
./scripts/smoke.sh
```

不想起数据库的时候，`cargo test --workspace` 仍然全绿——`core` / `shared` /
`cache` 三层不碰真库，`cache` 还带一套进程内内存后端。

---

## 三个进程为什么分开

| 进程 | 做什么 | 不做什么 |
|---|---|---|
| `im-api` | HTTP 写路径、鉴权、风控裁决、单事务落库 | 不碰 WS |
| `im-gateway` | WS 连接、按 `user_id` 分片、订阅与广播 | **不写库、不跑风控、不解析业务** |
| `im-worker` | 从 outbox 拉事件投递、证书过期、热度重算 | 不产生业务真相 |

上行 HTTP、下行 WS。不做 WS 双向收发：写路径要能无状态横向扩，WS 连接
只活在某一台上，双向收发会逼着跨节点转发、也会把慢客户端的背压传回
数据库事务。

---

## crate 分工

```
crates/
  shared/   配置、错误、ID、时间、摘要、JWT
  core/     权限位图、证书 gate、热度、风控 AST→指令流→求值→聚合、证书编号
  cache/    Redis 封装 + 进程内内存后端
  db/       全部 SQL、事务边界、行模型（不用 ORM）
  api/      HTTP 路由与 handler
  gateway/  WS 分片与广播
  worker/   outbox 投递与定时任务
```

`core` 是唯一允许放业务判断的地方，**零 IO、零异步**。想让某个判断能被
穷举单测，就必须能搬进 `core`；搬不进去说明它其实依赖外部状态，那它本来
也不该是纯函数。

---

## 关键约束（改代码前先看这几条）

1. **每个写 handler 第一行是 `require_perm`**，不做全局鉴权中间件——登录、
   注册、证书验真必须匿名可访问，豁免表一定会漏。
2. **业务真相只写 PG**，Redis 里的一切都必须能从 PG 重建。
3. **消息事务里同时写** 业务行 + `outbox` + `risk_decisions`。投递在事务外，
   由 worker 拉。事务回滚不能漏出「客户端收到了但库里没有」。
4. **广播走 `try_send`，失败即断连**，绝不阻塞。客户端按 `seq` 补洞。
5. **风控规则 `requires` 缺字段就整条跳过**，不把缺失当 0——否则 Redis 挂掉时
   速率规则会集体静默失效。
6. **证书快照自包含**，验真只靠快照 + Ed25519 签名，不回查业务表。
7. **授权只能向下**：不能授予自己没有的权限位（`can_grant`）、不能管理层级
   不低于自己的角色（`can_manage_role`）、新角色位置由服务端算
   （`max_assignable_position`）。三条都是 `core` 里的纯函数，有穷举单测。
8. **不信任 `X-Forwarded-For`，除非对端在 `IM_TRUSTED_PROXIES` 里**。IP 限流
   的判据只有一个：TCP 对端地址可不可信。判不出来就跳过 IP 维度，不猜。
9. **不物理删除**。删频道、解散公会都是 `deleted_at`；物理删会 `CASCADE`
   掉消息和审计日志，那等于「销毁证据」。

---

## 已实现的功能面

| 面 | 接口 |
|---|---|
| 身份 | 注册 / 登录 / 刷新 / 登出 / 改昵称头像 / 改账号 |
| IM | 频道 CRUD、成员增删、权限覆盖、转让群主、发消息（幂等 + 风控）、编辑、撤回、搜索、已读回执 |
| 公会 | 建会 / 加入 / 退出 / 邀请 / 封禁 / 审计、角色 CRUD、成员角色分配、成员列表、**转让 / 解散** |
| 证书 | 签发 / 吊销 / 查询 / 匿名验真（Ed25519 + JCS 快照） |
| 社区 | 建社区、发帖、信息流 / 热榜 / 搜索、点赞、评论 |
| 文件 | 预签名上传（SigV4，文件不经过业务进程）+ 上传后确认（服务端签名 `HEAD` 校验真实大小与类型） |
| 运营 | 风控规则热更新、规则 CRUD、判决查询；用户封禁、会话吊销、频道归档、帖子下架、审计日志、概览指标；`/admin/` 控制台 |
| 实时 | WS 下行：`message.created/updated/deleted`、`channel.read`、`channel.revoked`、`session.revoked` |

私有频道（`is_private`）让 `@everyone` 不打底——公开切私有**不会**自动补
成员表，这是刻意的：补表等于「悄悄地让所有人继续看得见」，和操作意图相反。

限流有四个维度：账号（登录失败）、用户、来源 IP、设备。**IP 维度只在
配了 `IM_TRUSTED_PROXIES` 的前提下有效**——没配就按 TCP 对端地址算，
前面有反向代理时所有用户会被算成同一个 IP。

---

## 验证

```bash
cargo test --workspace                   # 189 passed
cargo clippy --workspace --all-targets   # 0 条代码告警
cargo bench  -p im-core                  # 微基准：鉴权 2.8ns，风控 243ns
```

| 层次 | 手段 | 状态 |
|---|---|---|
| 业务判断 | 纯函数单测（`core` 68 个） | 全绿 |
| 上传确认判定 | `crates/api/src/storage.rs` 纯函数（9 个） | 全绿；`HEAD` 结果分类、超限、类型不符、缺 size 不算通过 |
| 管理后台鉴权 | `routes/admin_console.rs` | 白名单句柄；封禁走事务内改状态+吊销会话+写出箱事件 |
| SQL 列名 / 约束 | `crates/db/tests/integration.rs`（3 个 `#[ignore]`） | 编译通过，**未在真库上跑过** |
| HTTP 契约 | `scripts/smoke.sh` | 需要起服务 |
| 延迟分位 | `scripts/load.sh` | 需要起服务，无实测数字 |

仓储层用运行时绑定查询，**列名写错编译期不报错**——这是集成测试存在的
唯一理由，也是当前最大的验证缺口。

---

## 文档

| 文件 | 内容 |
|---|---|
| `docs/architecture-plan.md` | 主线方案：拓扑、数据模型、模块设计、SLO、里程碑 |
| `docs/implementation.md` | **当前实现现状**：能跑什么、接口清单、没做什么 |
| `docs/risk-engine.md` | 风控引擎：AST、编译、求值、阈值、灰度、降级 |
| `docs/guild-certificate.md` | 证书：三类证书、编号、快照签名、gate 判定、反伪造 |
| `docs/concurrency.md` | 并发：容量预算、超时预算、分片、背压分层、锁规则 |
| `docs/reference-notes.md` | 从 Mattermost / SheQu 抄了什么、没抄什么 |

接口清单与状态以 `docs/implementation.md` 为准，它是随代码更新的那份。
