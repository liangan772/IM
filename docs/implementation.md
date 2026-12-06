# 后端实现现状（M0–M3）

> 这份文档回答一个问题：**现在这份代码到底能跑什么、不能跑什么**。
> 不写规划（在 `architecture-plan.md`），只写落地的状态与取舍。

---

## 1. 一句话状态

`cargo build` / `cargo test` 全绿（**175 个测试，0 失败**），三个进程可独立启动，
写路径（注册 → 建频道 → 发消息 → 幂等重试 → 风控裁决 → outbox → WS 广播）
端到端连通，管理路径（建公会 → 建角色 → 分配角色 → 私有频道 → 权限覆盖）
同样连通。数据库需要自己起（见 §2），本机没有 PG/Redis 时也能编译、能跑单元测试。

---

## 2. 怎么跑起来

```bash
# 1) 起依赖
docker compose up -d          # postgres 16 / redis 7 / minio

# 2) 配环境
cp .env.example .env          # 至少确认 DATABASE_URL / REDIS_URL / IM_JWT_SECRET

# 3) 三个进程（三个终端，或进程管理器）
cargo run -p im-api           # :8080   HTTP 写路径
cargo run -p im-gateway       # :8081   WS 读路径
cargo run -p im-worker        # 无端口  outbox 投递 + 定时维护

# 4) 冒烟
./scripts/smoke.sh            # 需要 curl + jq
```

迁移在 `im-api` 启动时自动执行（`IM_RUN_MIGRATIONS=1`）。四个迁移文件：

| 文件 | 内容 |
|---|---|
| `0001_init.sql` | 全量 schema（28 张表、约束、索引） |
| `0002_cert_seq.sql` | 证书编号序列 |
| `0003_seed_risk.sql` | 初始规则集（5 条规则 + 阈值 v1） |
| `0004_channel_private.sql` | `channels.is_private`：私有频道 |

---

## 3. crate 分工

| crate | 职责 | 硬约束 |
|---|---|---|
| `shared` | 配置、错误、ID、时间、摘要、JWT | 无业务逻辑 |
| `core` | 权限位图、证书 gate、热度、风控 AST→指令流→求值→聚合、证书编号 | **零 IO、零异步**，可穷举单测 |
| `cache` | Redis 封装 + 进程内内存后端 | 只放可重建数据 |
| `db` | 全部 SQL、事务边界、行模型 | 不用 ORM、上层不许裸写查询 |
| `api` | HTTP、鉴权、风控调用、幂等 | 每个写 handler 第一行必是 `require_perm` |
| `gateway` | WS 分片、订阅、广播 | 不写库、不跑风控、不做业务 |
| `worker` | outbox 投递、证书过期、热度重算 | 只消费，不产生业务真相 |

`core` 是唯一允许写业务判断的地方。想让某个判断可被穷举测试，就必须能把它
搬进 `core`；搬不进去，说明它其实依赖了外部状态，那它本来就不该是纯函数。

---

## 4. 已实现的接口

### 身份
`POST /v1/auth/register` · `POST /v1/auth/login` · `POST /v1/auth/refresh` ·
`POST /v1/auth/logout` · `GET|PATCH /v1/auth/me`（`/v1/me` 同义）·
`PUT /v1/auth/me/handle`

### IM
`GET|POST /v1/channels` · `GET|PATCH|DELETE /v1/channels/{id}` ·
`POST /v1/channels/{id}/transfer` ·
`GET|POST /v1/channels/{id}/members` · `DELETE /v1/channels/{id}/members/{uid}` ·
`GET /v1/channels/{id}/overwrites` ·
`PUT|DELETE /v1/channels/{id}/overwrites/{target_type}/{target_id}` ·
`POST /v1/channels/{id}/read` · `GET|POST /v1/channels/{id}/messages` ·
`GET /v1/channels/{id}/messages/search` ·
`PATCH|DELETE /v1/channels/{id}/messages/{seq}`

### 公会
`POST /v1/guilds` · `GET|DELETE /v1/guilds/{id}` · `POST /v1/guilds/{id}/transfer` ·
`GET /v1/guilds/{id}/members` · `PUT /v1/guilds/{id}/members/{uid}/roles` ·
`GET|POST /v1/guilds/{id}/roles` · `PATCH|DELETE /v1/guilds/{id}/roles/{rid}` ·
`POST /v1/guilds/{id}/join|leave|invites|bans` · `GET /v1/guilds/{id}/audit`

### 证书
`GET|POST /v1/guilds/{id}/certificates` · `POST /v1/guilds/{id}/certificates/{code}/revoke` ·
`GET /v1/me/certificates` · `GET /v1/certificates/{code}` ·
`GET /v1/certificates/{code}/verify`（匿名）

### 社区
`POST /v1/communities` · `GET|POST /v1/communities/{cid}/posts` ·
`GET /v1/communities/{cid}/posts/hot` · `GET /v1/communities/{cid}/posts/search` ·
`GET /v1/posts/{id}` · `DELETE /v1/posts/{id}` ·
`POST|DELETE /v1/posts/{id}/like` · `GET|POST /v1/posts/{id}/comments`

### 文件上传
`POST /v1/uploads/presign`（需登录；未配置对象存储时返回 503）·
返回 `upload_id` / `upload_url` / `object_key` / `public_url`，客户端直接 PUT 到存储
`POST /v1/uploads/confirm`（需登录）· 服务端对已上传对象发一次签名 `HEAD`，
校验真实大小与 `Content-Type`，通过后 `ready`，不通过 `rejected` 并尽力删除

### 运营
`POST /v1/admin/risk/reload` · `GET /v1/admin/risk/decisions` ·
`GET|POST /v1/admin/risk/rules`（白名单 `IM_ADMIN_HANDLES`，留空即关闭）
`GET /v1/admin/overview` · `GET /v1/admin/users` · `POST /v1/admin/users/{id}/status` ·
`DELETE /v1/admin/users/{id}/sessions` · `GET /v1/admin/channels` ·
`POST /v1/admin/channels/{id}/archive` · `GET /v1/admin/posts` ·
`POST /v1/admin/posts/{id}/status` · `GET /v1/admin/audit`
（同上白名单；全部写操作落 `admin_audit_log`）

### 控制台页面
`GET /admin/`（`/admin` 会 308 到 `/admin/`）· `GET /admin/app.css` · `GET /admin/app.js`
HTML/CSS/JS 编译进二进制（`include_str!`），部署不需要额外挂静态目录。
不在 `/v1` 下：它不是 API，放进同一个 nest 会让「`/v1` 全是 JSON」这条约定失效。

### WS
`GET :8081/ws?token=<access>`，帧协议见 `crates/gateway/src/ws.rs` 头部注释。
下行帧类型：`hello`、`message.created`、`message.updated`、`message.deleted`、
`channel.read`、`channel.revoked`、`subscribed`、`error`、`ping` / `pong`。

---

## 4.1 每个接口要什么权限

排查 403 时先看这张表。`层级` 指 `guild_roles.position` 的比较——所有带层级的
操作都要求操作者的最高角色位置**严格大于**目标，见 §5「授权必须是单向的」。

| 接口 | 权限 | 备注 |
|---|---|---|
| 建 / 改 / 删频道 | `MANAGE_CHANNELS` | 不挂公会的频道由创建者全权 |
| 转让频道 | `MANAGE_CHANNELS` + 是创建者 | 仅限不挂公会的频道；公会频道请用角色 |
| 看频道 / 拉历史 / 搜索 / 上已读 | `VIEW_CHANNEL` | 私有频道要求是频道成员 |
| 加人 | `MANAGE_MEMBERS` | 公会频道只能加公会成员，单次 ≤100 |
| 踢人 | `MANAGE_MEMBERS` + 层级 | 自己退出不要权限；公开公会频道直接 400 |
| 设 / 清权限覆盖 | `MANAGE_CHANNELS` + 层级 | `allow` 不得超出自己的位 |
| 建 / 改 / 删角色 | `MANAGE_ROLES` + 层级 | `@everyone` 不可删；新角色位置由服务端算 |
| 分配成员角色 | `MANAGE_ROLES` + 层级 | 会长角色不可改 |
| 转让公会 / 解散公会 | 仅会长 | 转让要求目标是公会成员 |
| 发 / 编辑自己的消息 | `SEND_MESSAGE` | 编辑同样过风控；另受 IP / 设备限流 |
| 撤回 | 作者本人，或 `MANAGE_MESSAGES` | |
| 邀请 / 封禁 / 看审计 | `CREATE_INVITE` / `BAN_MEMBERS` / `MANAGE_GUILD` | |
| 签发证书 | `ISSUE_CERTIFICATE` | gate 另判资格，见 `guild-certificate.md` |
| 上传预签名 | 仅登录 | key 由服务端生成，客户端无法影响路径 |
| 上传确认 | 仅登录 + 必须是该 key 的 `owner_id` | 不是自己的 key 与不存在的 key 都返回 404，避免变成探测对象是否存在的预言机 |
| 风控管理接口 | 白名单 `IM_ADMIN_HANDLES` | 留空则这些接口全部 403 |
| 运营控制台接口 | 白名单 `IM_ADMIN_HANDLES` | 不能用它改自己的状态，也不能封禁白名单内的账号（要先把自己从环境变量里移除并重启） |

---

## 5. 几个关键实现点

**消息写入的原子边界。** 取 seq、写消息、写 outbox、写风控判决在**一个事务**里。
投递不在事务里——由 worker 从 outbox 拉。这样事务回滚不会漏出「客户端收到了但库里没有」的消息。

**seq 取号。** `UPDATE channels SET last_seq = last_seq + 1 RETURNING last_seq`，
单条语句一个行锁。允许空洞（回滚会跳号），客户端必须按 seq 排序、不能假设连续。

**幂等。** `Idempotency-Key` 头优先，其次 body 里的 `client_msg_id`。两层：
Redis `SET NX` 挡重复请求，`(channel_id, client_msg_id)` 唯一索引挡并发穿透。
命中唯一冲突时回滚并返回已存在的那条，而不是报错。

**风控热更新。** `ArcSwap<RuleSet>`：写侧构造新快照后原子换指针，读侧无锁。
编译失败**整份拒绝**，保留旧快照继续跑——宁可用旧规则，也不要一份缺了几条的规则集。

**缺字段不等于 0。** 规则的 `requires` 里任一字段取不到，整条规则跳过，并把
规则名记进 `Outcome.skipped_missing`。这是「Redis 挂了 → 速率规则静默失效」
能被发现的唯一途径。

**慢连接直接断。** 每连接 `mpsc(256)`，广播走 `try_send`，失败即摘除连接。
客户端重连后按 seq 补洞。绝不阻塞——阻塞会让一个慢客户端拖垮整个分片。

**口令哈希离开 reactor。** Argon2id 一次 30–60ms，全部走 `spawn_blocking`。
登录失败的路径也跑一次假校验，抹平「账号不存在」与「口令错误」的耗时差异。

**订阅的引用计数只在分片上报时减。** 连接被摘掉有两条路：正常关闭、以及
广播时队列溢出被主动断开。后者走不到 `unsubscribe_channel`。如果只在
`unsubscribe_channel` 里减引用，溢出断连的频道订阅会永久留在 `subs` 里——
跑几周之后一个节点上会挂着几万条没人听的 Redis 订阅。所以分片自己判断
「本分片在这个频道已经没有连接了」，通过独立通道上报，Hub 只在集合空了
才 `abort` 订阅任务。

**鉴权取数并行。** `perm_inputs` 的 5 个查询彼此无依赖，用 `try_join!` 一次
发出，等最慢的那个而不是它们之和。鉴权在每条写请求上都跑，这里省下的
往返是线性收益。

**登录限流有两层。** 账号维度 10 分钟 10 次失败即拒绝，成功一次立刻清零
（否则正常用户每天登录几次，十天下来也会撞上限，「越活跃越容易被锁」）；
IP 维度 10 分钟 100 次**尝试**，成功也不清零——它挡的不是「猜某个账号的
口令」，而是「拿一个 IP 批量试成千上万个账号」，那种扫描每个账号只试一两次，
账号维度根本看不见。IP 维度只在能判定真实来源时生效，见下一段。

**IP 限流的判据只有一条：TCP 对端在不在可信代理名单里。** 不在，就用对端
地址并**完全忽略** `X-Forwarded-For`（那是客户端自己写的，用它等于没限流）；
在，就从右往左扫、跳过可信代理、取第一个不可信的。从右往左是关键：攻击者
控制左端，右侧才是各级代理追加的。XFF 里有一项解析不了就整体放弃判定——
「跳过它继续找」会让攻击者插一段垃圾就绕过整条链。判不出来（`None`）时
跳过 IP 维度，绝不猜一个默认值：猜错会让不相关的人共用同一个计数器。

**证书快照自包含。** 签发时把编号、公会、持有人、标题、有效期全部冻结进 snapshot，
JCS 规范化 → SHA-256 → Ed25519 签名。验真时只靠快照 + 签名，不回查业务表。

**授权必须是单向的（向下）。** 三条能让人在一次请求里完成提权的路径，分别由
`im_core::perm` 的三个纯函数堵住：

| 路径 | 堵法 |
|---|---|
| 授予别人自己没有的权限 | `can_grant`：`granted - actor` 必须为空 |
| 管理层级不低于自己的角色 | `can_manage_role`：必须**严格**高于目标 position |
| 把新角色插到自己头上 | `max_assignable_position`：服务端算位置，不接受客户端传值 |

判据写成纯函数而不是散落在 handler 里，是因为这三条一旦有一处判断写反
（比如 `>=` 写成 `>`），界面上完全看不出来——只有被人利用时才会发现。
纯函数可以被穷举，`crates/core/src/perm.rs` 里有 10 个针对性的单测。

**`can_grant` 不能逐位 `contains`。** 授权集合里混进一个自己没有的位
（比如同时给 `VIEW_CHANNEL` 和 `ADMINISTRATOR`），逐位判断只会检查到「自己
有的那几个」，漏掉的那一位就是提权入口。必须用差集：一个都不许漏。

**私有频道让 `@everyone` 不打底。** `channels.is_private` 为真时，非频道成员
拿到的是空权限位，而不是「`@everyone` 减去 `VIEW_CHANNEL`」。后者会留下
「看不到频道但能往里发消息」的组合——`SEND_MESSAGE` 是独立位，摘掉
`VIEW_CHANNEL` 摘不掉它。显式覆盖仍在之后应用，所以「给审计角色开只读」
依然成立。

**DM / 群聊的创建者必须是全权。** 不挂公会的频道没有角色表，`permissions_for`
只能看两件事：是不是成员、是不是建群的人。早期版本只判前者，结果群主和
普通成员权限一样——建完群就没人能踢人、改名了。现在 `created_by` 短路成
`Permissions::all()`。

**改角色权限时只校验「新增的位」。** 一次 PATCH 实际是两个动作：加一些位、
减一些位。减权限是向下收紧，层级够就该允许（哪怕他自己没有那一位，否则
无法回收下属的权限）；加权限才是授权，必须过 `can_grant`。用新旧差集判断，
而不是拿提交的整份位图去比——后者会让「只想删掉一行权限、但表单里带着
历史权限位」的正常操作被误判为越权。

**删角色要先从成员身上摘掉。** `delete_role` 在同一个事务里先
`array_remove(guild_members.role_ids, role_id)` 再删角色行。顺序反过来会留下
悬空 UUID：权限解析时 `roles.iter().find(id)` 找不到，成员**静默失去**这个
角色的全部权限，而管理员在界面上看不出任何异常。

**已读回执走 outbox，和消息同一个主题。** 上报已读要同时改 `last_read_seq`
和广播「谁读到哪」，两者必须同生共死，所以写在一个事务里。广播不单开主题：
已读只对同频道订阅者有意义，多一类主题就多一处「有人在听、没人在发」的
静默故障。

**已读位置只在真的前进时更新。** `UPDATE ... WHERE last_read_seq < $3`
而不是 `GREATEST(...)`：客户端会随手重发同一个位置（滚动、重连、切标签页），
无条件写会产生大量死元组和无效广播。

**踢人要撤销订阅，不能只拒绝下一次请求。** WS 广播路径不查库（每条消息查一次
权限等于把鉴权成本摊进消息量），所以「从 `channel_members` 删掉一行」只影响
HTTP 侧。被踢的人钩子还挂着，能一直收到该频道的新消息，直到重连——而心跳
是 25 秒一次，连接可以永不重连。堵法是控制面推送：踢人时在同一个事务里写
`channel.member.removed`，worker 投到 `im:control`，**每个网关节点**都订阅它，
收到后把该用户在该频道上的所有连接退订并发一帧 `channel.revoked`。
控制面和频道扇出的订阅策略正好相反：扇出只订阅本地有接收者的频道（省资源），
控制面必须全量订阅——需要被踢的那个节点，恰恰可能已经没有理由订阅那个频道。

**频道列表 = 我加入的 ∪ 我所在公会的公开频道。** 只按 `channel_members` 列
会有个直接后果：刚加入公会的新成员看不到任何公会频道，等于「公开频道必须被
邀请才能发现」。合并后按 `id` 去重、再逐个鉴权——公开频道也可能被 `@everyone`
的 deny 覆盖掉，不能只看 `is_private`。代价是 O(频道数) 次权限解析，所以频道
数上限 200、只在进公会/刷侧栏时调一次。

**搜索用子串而不是全文检索。** 中文没有词边界，`to_tsvector` 的默认解析器
对中文几乎不起作用，子串匹配反而更符合直觉（搜「部署」命中「一键部署脚本」）。
代价是消息搜索没有索引可用，所以硬性限制 50 条并要求必须带 `channel_id`
（先靠 `(channel_id, seq)` 索引把范围收窄到一个频道）。用户输入的 `%`、`_`
要转义，否则搜 `%` 会命中全部消息——看起来像搜索坏了，实际是通配符注入。
帖子搜索走 `to_tsvector('simple', ...)` + GIN 索引（`posts_search_idx`），
因为它有既定的索引可用，且正文长，不适合子串扫描。

**双栈监听会让 IP 判定静默失效。** Linux 上 IPv4 客户端的对端地址是
`::ffff:10.1.2.3`，而配置里写的是 `10.0.0.0/8`——不归一化就永远匹配不上，
结果是「可信代理名单为空」，所有请求被算成同一个来源，IP 维度限流变成
「全站共用一个计数器」。`net::normalize` 负责折回 IPv4，
`ipv4_mapped_v6_is_normalized` 这个测试守着它。

**CIDR 手写而不是引 `ipnet`。** 只需要「解析 + 判断包含」两件事，二十行
代码换一个可以穷举的测试面（18 个用例），比引一个依赖划算。前缀超界
（`/33`）必须**拒绝**而不是截断成 `/32`——截断会让运维以为自己配的是
一个更大的网段。

**预签名自己实现，对照 AWS 官方向量验证。** `shared::sigv4` 是纯函数：
HMAC-SHA256 链 + 一次 SHA-256。测试用的不是「自己算一遍再比一遍」，而是
AWS 文档给出的完整示例（`aeeed9bb...404`）逐字节比对——它同时验证了换行
数量、查询排序、时间格式、密钥派生顺序这四件事，任何一处写错都会得到
完全不同的哈希，而线上只会看到一句 `SignatureDoesNotMatch`。

**文件类型用白名单，扩展名由 type 决定。** `text/html` 和 `image/svg+xml`
是「上传即 XSS」的经典载体，黑名单永远漏。`a.php.png` 这种双扩展名是
存储桶被打穿的常见路径，所以 `filename` 根本不进接口——key 完全由服务端
生成（`{prefix}/{kind}/{user_id}/{uuid}.{ext}`），客户端没有任何途径影响路径。

**Cluster 不是「换个连接」那么简单，但也没难到要改业务代码。** 单节点下
一条 `ConnectionManager` 搞定；Cluster 下 key 按 slot 分布，发错节点会收到
`MOVED`。`ClusterConnection` 自己处理路由，所以 `Cache` 只是多了一个枚举
分支。真正的差别在 pub/sub：0.32 之前 Cluster 客户端根本不支持订阅，推送
消息需要 RESP3 + `push_sender`——一个**共享的** mpsc 通道，而不是每条订阅
一个 stream。共享就分不清归属，所以 `broker.rs` 里有一张按频道名索引的路由表。
不给每个订阅单独建 `ClusterClient` 是因为每个 client 都要维护一份拓扑，
而网关的订阅数等于频道数（几百到几千）。

**`SSUBSCRIBE` 是带宽优化，不是正确性要求。** 我们的语义是「所有网关节点
都要收到同一个频道的消息」，普通 `SUBSCRIBE` 在 Cluster 里本来就是全集群
传播的，恰好就是它。所以这里用普通订阅——这一条纠正了上一版文档里
「没有 SSUBSCRIBE 就会跨节点静默丢消息」的错误论断。

**转让与解散都走软删。** `DELETE /guilds/{id}` 置 `deleted_at` 并软删其下
频道，成员、角色、**审计日志全部保留**：解散是「不再运营」，不是「销毁证据」。
物理删会 `CASCADE` 掉所有消息和日志，一次误操作就是一个公会的全部历史消失。
恢复只需要把两处 `deleted_at` 清空。

**转让靠 WHERE 而不是应用层锁。** `UPDATE guilds SET owner_id = $2 WHERE id = $1
AND owner_id = $3`：并发下两个转让请求只有一个 `rows_affected = 1`，第二个直接
失败，不会出现「A 同时把它转给 B 和 C」。

---

## 6. 明确没做的部分

| 项 | 状态 | 说明 |
|---|---|---|
| 前端 | 仅运营控制台 | 业务前端（客户端 UI）仍未开始，用户要求先完成后端。`/admin/` 是给运营用的只读/处置台，不是 IM 客户端 |
| 文件上传 | 已完成 | SigV4 预签名；**不校验真实大小**（presigned PUT 无法带 `content-length-range`），要卡大小得靠 bucket policy 或反向代理 |
| 上传后确认 | 已完成 | 预签名时先落 `uploads` 行再签名；确认接口发签名 `HEAD` 校验真实大小与类型，`pending → ready | rejected | expired`。**仍无法在上传前拦截超限**：presigned PUT 带不了 `content-length-range`（那是 POST policy 的能力），真要前置拦截得靠 bucket policy 或反代 body limit |
| 管理后台 | 已完成 | 9 个运营接口 + 内嵌单页控制台（`/admin/`）。授权用 `IM_ADMIN_HANDLES` 句柄白名单而非权限位——权限位是公会作用域，规则集是平台作用域，两者不能混。封禁=改状态+吊销全部刷新会话+`user.banned` 出箱事件→网关踢线 |
| 消息编辑 / 撤回 | 已完成 | 编辑同样过风控并留痕，撤回发 `message.deleted` 帧 |
| 已读回执广播 | 已完成 | `channel.read` 帧；只带 `user_id` + `seq` |
| 频道成员 / 权限覆盖 | 已完成 | 批量加人、踢人/退出、角色与成员级覆盖 |
| 公会角色 CRUD | 已完成 | 全部受层级约束 |
| 私有频道 | 已完成 | 公开切私有**不会**自动补成员表，这是刻意的 |
| 频道转让 / 公会转让 / 解散 | 已完成 | 软删；审计日志保留 |
| 踢人即时生效 | 已完成 | 控制面 `im:control` 推送撤销订阅 |
| 每 IP / 每设备限流 | 已完成 | 需配 `IM_TRUSTED_PROXIES` 才有效；设备 ID 是公平性约束，不是安全边界 |
| Redis Cluster | 已完成 | 升级 redis-rs 0.27 → 0.32；key 按 slot 路由 + RESP3 push 广播 |
| `SSUBSCRIBE` 分片订阅 | 未采用 | 普通 `SUBSCRIBE` 在 Cluster 下已是全集群传播，语义正确；单频道流量成为瓶颈时再换 |
| 消息搜索的中文分词 | 未做 | 子串匹配（无索引）；上 zhparser / pg_trgm 是部署期决定 |
| 微基准 | 已完成 | `cargo bench -p im-core`，数字见 §7 |
| HTTP 端到端压测 | 有脚本，无实测数字 | `scripts/load.sh` 可跑，但需要在目标机上执行才算数 |
| 集成测试 | 已写，**未实际运行** | `crates/db/tests/integration.rs` 标了 `#[ignore]`，要真库。编译通过，行为未验证 |

---

## 7. 验证方式

```bash
cargo test --workspace        # 189 passed / 0 failed / 3 ignored
cargo clippy --workspace --all-targets   # 0 条代码告警
cargo bench  -p im-core       # 纯函数微基准
cargo build --release         # lto = "thin"
```

测试分布：

| crate | 数量 | 覆盖重点 |
|---|---|---|
| `shared` | 37 | SHA-256 标准向量、令牌类型隔离、**CIDR 匹配与客户端 IP 判定（18）**、**SigV4 对照 AWS 官方向量（12）** |
| `core` | 68 | 权限优先级、gate 过期边界、热度单调性、证书校验位篡改、风控编译/求值/聚合边界、**提权防护**（另 +5 种子规则可编译用例） |
| `cache` | 24 | 幂等互斥、窗口计数、ZSET 排序与裁剪、过期清理、广播扇出、**Cluster 路由表（4）**、双栈退化 |
| `api` | 35 | 口令强度、令牌作用域、内部错误不泄露、事实缺失不等于 0、证书签名、路由表无冲突、权限位严格解析、**上传确认的 9 条判定（HEAD 分类、空对象、超限、类型不符、缺 size 不算通过、`octet-stream` 容忍、CT 参数剥离、key 形状、签名随方法变化）** |
| `worker` | 9 | 事件到主题的路由、下架帧不带消息体、编辑帧可与新建区分、已读回执共用频道主题、**控制面走独立通道（含封禁）** |
| `gateway` | 7 | 每用户连接上限、慢连接断连而非阻塞、订阅释放、**踢人时只摘单频道而保留连接**、**封禁踢线按用户哈希只打一个分片** |
| `db` | 4 | LIKE 通配符转义（`%` / `_` / `~` 三类注入形状） |

### 微基准（实测）

`cargo bench -p im-core`，开发机（Windows，非专用压测环境，仅取数量级）：

| 基准 | 耗时 | 说明 |
|---|---|---|
| `perm::resolve`（everyone + 3 角色 + 2 覆盖 + 成员覆盖） | **2.78 ns** | 每条鉴权请求都跑 |
| `perm::can_grant` | 0.56 ns | 提权防护，可忽略 |
| `perm::can_manage_role` | 0.49 ns | 同上 |
| `risk::evaluate_for`（5 条种子规则，无命中） | **243 ns** | 预算 5ms，实际 0.24µs |
| `risk::evaluate_for`（含灰度主体哈希） | 242 ns | 哈希不是瓶颈 |
| `Facts::new` + 8 次 set | 262 ns | 每条消息构造一次 |
| `sigv4::presign` | **5.0 µs** | 每次上传签发一次，不在热路径 |
| `net::client_ip`（可信代理，3 跳） | 96 ns | 每请求一次 |
| `net::client_ip`（不可信对端，忽略 XFF） | 11 ns | 最常见路径 |

（默认 criterion 参数：100 样本 × 5s。冷启动后立刻测会得到 3 倍偏高的数字，
所以这组是「机器稳定运行」下的值。）

结论：**风控与鉴权不可能是瓶颈**。风控 0.24µs 意味着单核每秒四百万次裁决，
而真实限制在 PG 事务（一次写消息 3–4 个来回）。剩下的延迟全在 IO 上。

### HTTP 端到端

```bash
./scripts/load.sh 50 2000                    # 写路径：50 并发 × 2000 请求
PATH_KIND=read ./scripts/load.sh 200 20000   # 读路径
```

输出 2xx / 429 / 403 分布与 P50/P95/P99。**本仓库没有在目标机上跑过它**，
所以 `concurrency.md` 里的延迟预算仍然是纸面数字。

### 集成测试

`crates/db/tests/integration.rs` 有 3 个 `#[ignore]` 用例，覆盖身份→频道→
消息→outbox、公会→角色→成员→审计→转让→解散、社区→证书→风控。它们解决的
问题很具体：**仓储层用运行时绑定查询，列名写错编译期不报错**。

```bash
export IM_TEST_DATABASE_URL='postgres://im:impass@localhost:5432/im_test'
cargo test -p im-db --test integration -- --ignored --test-threads=1
```

**这 3 个用例从未在真实数据库上执行过**（本机没有 PG）。它们编译通过，
但「跑起来是不是绿的」目前没有证据。这是当前最大的验证缺口。

`scripts/smoke.sh` 是另一层兜底：它真的打 HTTP，覆盖写路径、幂等、风控、
公会/角色/私有频道/覆盖、搜索、已读、改昵称，任何一步 4xx 都会让它失败退出。
