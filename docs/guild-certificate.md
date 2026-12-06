# 公会证书子系统 —— 详细设计

参照 SheQu（方块竞技场）的「公约 / 证书」实现：内置诚信与社区两份公约，版本变更自动失效，负责人证书与公约签署证书可导出、打印、盖运营印章。本文把它扩展为公会域的一等子系统。

---

## 1. 证书在系统里承担什么

不是装饰。它承担三件事，缺一件就不该上这个模块：

1. **资格门槛（gate）**：没持有效证书，不能发起约战、不能锁定名单、不能管理频道。这是 SheQu 里 `agreements.gate` 的语义——「未签署时不能发起约战、提交比分、确认结果或发起争议」。
2. **对外背书**：平台给公会/个人盖章，第三方可独立验真（扫码或离线公钥校验），不需要信任本站页面。
3. **责任追溯**：证书绑定签发时的快照（公会名、负责人、公约版本、有效期），公会改名、换负责人、公约升版都不影响已发证书的原文，事后可查「当时是以什么身份、签的哪一版」。

---

## 2. 三类证书

| kind | 名称 | 持有人 | 绑定对象 | 触发 | 有效期 |
|---|---|---|---|---|---|
| `charter` | 章程 / 公约签署证书 | 个人 | `agreement_id + version` | 签署公约成功 | 随公约版本，升版即失效 |
| `office` | 职务证书 | 个人 | `guild_id + role_id + 任期` | 就任负责人/管理 | 随任期，卸任即失效 |
| `qualification` | 公会资质证书 | 公会 | `guild_id + 等级 + 审核结论` | 审核通过 | 12 个月，到期需复审 |

三者共用一张表与一套签发流程，差异只在 `template_id`、绑定字段与失效条件。用统一模型而不是三套表，是因为验真、吊销、渲染、审计这四件事对三者完全一样。

---

## 3. 数据模型

```sql
cert_templates(
  id uuid pk, kind text, name text, version int,
  title_tpl text,        -- "{{guild_name}} 公会负责人证书"
  body_tpl text,         -- Markdown，含占位符
  layout jsonb,          -- 版式：字体、字号、印章位置、边框
  seal_key text,         -- 印章图对象存储 key
  active bool, created_at, unique(kind, version)
);

certificates(
  id uuid pk,
  code text unique,                  -- 人可读编号，含校验位
  kind text not null,
  template_id uuid not null,
  guild_id uuid,                     -- qualification / office 必填
  holder_user_id uuid,               -- charter / office 必填
  status text not null,              -- issued|superseded|revoked|expired
  snapshot jsonb not null,           -- 签发时冻结的展示数据
  issued_at timestamptz not null,
  expires_at timestamptz,
  revoked_at timestamptz, revoke_reason text, revoked_by uuid,
  superseded_by uuid,                -- 被哪张新证书取代
  signature text not null,           -- base64 Ed25519
  key_id text not null,
  payload_sha256 text not null,      -- 规范化载荷摘要，验真时先用它比对
  created_at timestamptz default now()
);

certificate_events(
  id bigint, cert_id uuid, from_status text, to_status text,
  actor_id uuid, reason text, at timestamptz
);

-- 供权限判定与列表使用的物化投影，避免每次 join 多表
cert_projection(
  guild_id uuid, holder_user_id uuid, kind text,
  active bool, valid_until timestamptz,
  primary key (guild_id, holder_user_id, kind)
);

cert_verify_log(
  id bigint, code text, ip inet, ua text, result text, at timestamptz
);
```

`cert_projection` 是刻意的冗余：权限判定在消息发送、频道管理这些热路径上，每次 JOIN `certificates` 再解 jsonb 太贵。投影表只存「有没有、到什么时候」，由证书状态变更事件驱动更新，每日对账修正。

---

## 4. 编号设计

格式：`{KIND}-{YY}{MM}-{8 位 Base32}-{校验字符}`

- `KIND`：`CH`（章程）/ `OF`（职务）/ `QA`（资质）
- 例：`QA-2512-7K3M9XQ2-H`

末位校验字符用 **mod-37**（0-9 + A-Z），对前 15 位做加权求和。作用：

1. 人工录入/电话核对时能立刻发现错一位；
2. 批量枚举扫号时，命中率降到 1/37，配合验真接口限流即可挡住；
3. 编号本身不携带自增语义，不泄露签发总量。

生成用独立的 PG 序列 + Base32 编码，`code` 上建唯一索引，冲突重试 3 次。

---

## 5. 签发流程

```
校验前置条件（权限 + gate + 风控）
  → 取模板（kind + 当前版本）
  → 组装 snapshot（冻结所有展示字段）
  → 规范化序列化（RFC 8785 JCS，键排序、数字规范化）
  → sha256 → payload_sha256
  → Ed25519 签名（私钥在 KMS/HSM，进程内只持句柄）
  → 单事务：INSERT certificates + certificate_events + 更新 cert_projection
  → outbox 事件 cert.issued → 通知 + 缓存失效
```

### 5.1 快照冻结

`snapshot` 必须**自包含**：渲染证书所需的一切都在里面，不再回查业务表。

```json
{
  "v": 1,
  "code": "QA-2512-7K3M9XQ2-H",
  "kind": "qualification",
  "guild": { "id": "...", "name": "方块竞技场", "slug": "blockarena", "level": "A" },
  "holder": null,
  "agreement": null,
  "issuer": { "org": "平台运营", "key_id": "k2026-01" },
  "issued_at": "2026-12-06T10:30:00Z",
  "expires_at": "2027-12-06T10:30:00Z",
  "terms": { "review_cycle": "annual", "scope": "competitive" }
}
```

为什么必须冻结：公会改名、换负责人、等级调整之后，用户手里那张纸不会变。若渲染时回查业务表，三年前发的证书会显示今天的公会名——那就是伪造文书。SheQu 的「名单快照」是同一个思想（参赛人员必须与锁定快照一致，名单外上场即违约）。

### 5.2 签名与验真

- 算法：Ed25519（`ed25519-dalek`），64 字节签名，base64 存库。
- 私钥：KMS 托管，进程只拿签名句柄；`key_id` 记录到证书，公钥可公开下载。
- 规范化：RFC 8785（JCS）保证「同内容同字节」，避免因 JSON 键序不同导致验签失败。

公开验真接口：

```
GET /v/{code}
→ 200 {
    valid: true,
    status: "issued",
    payload: { ...snapshot... },
    payload_sha256: "...",
    signature: "...",
    key_id: "k2026-01",
    public_key_url: "/v/keys/k2026-01.pem",
    checked_at: "..."
  }
→ 404 { valid: false, reason: "not_found" }
```

离线验真：导出的 PDF 内嵌同一段 `payload + signature + key_id`（PDF 元数据 + 页脚二维码指向 `/v/{code}`）。第三方拿到公钥即可独立校验，不依赖本站数据库。

**必须明确写在证书页脚的一句话**：「本证书效力以在线验真结果为准」。已导出的 PDF 收不回来，吊销后只能靠验真接口失效。

### 5.3 渲染

- 模板以 SVG 存放（`layout` 描述槽位），服务端用占位符替换生成 SVG。
- 需要 PDF 时用 `resvg` 渲染为图片再嵌入 PDF，或直接走 `svg2pdf`。**渲染是 CPU 密集操作，必须 `spawn_blocking`**，不占 reactor 线程（见并发文档 §3）。
- 印章：预置印章图为底，叠加动态文字（公会名 + 日期 + 编号）→ 合成后不缓存原图，缓存最终产物到对象存储，key 为 `cert/{code}/{template_version}.svg`。
- 字体必须内嵌（中文字体文件体积大，放对象存储，启动时校验 sha256），否则跨机器渲染出的版式会漂移。

渲染产物按 `(code, template_version)` 缓存，证书内容不可变，缓存永不失效（吊销只改状态，不改图；吊销态在页面层叠加水印，不重渲）。

---

## 6. 状态机

```
issued ──升版/换任/复审──▶ superseded（保留，可查历史）
issued ──违规/材料造假──▶ revoked（终态）
issued ──到期──▶ expired（由 worker 扫描过期，非人工）
superseded / expired ──重新签发──▶ 新证书（superseded_by 回填旧记录）
```

约束（DB 层 + 应用层双重保证）：

- `revoked` 是终态，不可复活；要恢复只能重新签发。
- 同一 `(guild_id, holder_user_id, kind)` 同时最多一张 `issued`：用**部分唯一索引**。

```sql
CREATE UNIQUE INDEX ON certificates (guild_id, holder_user_id, kind)
  WHERE status = 'issued' AND kind <> 'charter';
```

`charter` 例外（同一人可能同时持有多份不同公约的签署证书），改为按 `(guild_id, holder_user_id, agreement_id, version)` 唯一。

- 每次状态变更写 `certificate_events`，append-only，含操作人、理由、IP。

---

## 7. 与公约（agreement）的联动

公约模型直接沿用 SheQu 的做法并补齐：

```sql
agreements(id text pk, title, short, version, scope, summary,
           gate text, clauses jsonb, active bool, builtin bool,
           created_at, updated_at);

signatures(agreement_id text, user_id uuid, version text, signed_at timestamptz,
           primary key (agreement_id, user_id));
```

- `gate` 存「未签署时的限制」文案，实际校验走代码里的 `GateCode` 枚举（文案会改，枚举不会）。
- **版本比对即失效**：`is_signed(user, id) = signatures.version == agreements.version`。公约从 `v1.2` 升到 `v1.3`，所有人的签署自动失效，必须重签；旧签署记录不删，保留历史。
- 签署成功 → 事务内写 `signatures` + 触发 `charter` 证书签发（异步，失败不阻塞签署，靠 outbox 重试）。
- 内置两份（诚信 / 社区）不可停用、不可删除：应用层拦截 + `builtin` 标志，与 SheQu 一致。

这样「签了公约」和「有证书」是同一件事的两种视图，不是一个多余的副本。

---

## 8. 权限 gate 判定

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Gate { DeclareMatch, LockRoster, ManageChannel, CreateTeam, SubmitResult }

pub fn can(p: &CertProjection, gate: Gate, now: Timestamp) -> bool {
    let need: &[CertKind] = match gate {
        Gate::DeclareMatch => &[CertKind::Office],
        Gate::LockRoster   => &[CertKind::Office],
        Gate::CreateTeam   => &[CertKind::Qualification, CertKind::Charter],
        Gate::ManageChannel=> &[CertKind::Office],
        Gate::SubmitResult => &[CertKind::Office],
    };
    need.iter().all(|k| p.is_active(*k, now))
}
```

`is_active(kind, now) = active && valid_until > now`。纯函数，参数化单测：四种 kind 状态 × 过期边界（`now == valid_until` 视为过期，不留 ±1ms 歧义）。

判定失败返回的文案必须是**可行动的**：「需持有有效的公会负责人证书，当前证书已于 2026-11-30 过期，请负责人重新申领」，而不是「权限不足」。

---

## 9. 与风控引擎的联动

证书申请是伪造材料的高发点，必须过引擎（见 `risk-engine.md`）。专用事实与规则：

| 事实 | 说明 |
|---|---|
| `cert.kind` | 申请类型 |
| `guild.age_days` | 公会成立天数 |
| `guild.member_count` | 成员数 |
| `guild.violation_90d` | 90 天内违规次数 |
| `applicant.verified_kind` | 申请人是否已做实名/机构认证 |
| `cert.material_name_match` | 材料中名称与库内公会名的相似度（0–1） |
| `cert.duplicate_owner` | 同负责人是否已持有多张资质证书 |

样例规则：

```json
{ "scope": "cert.apply",
  "when": { "any": [
    { "fact": "cert.material_name_match", "op": "lt", "value": 0.8 },
    { "fact": "guild.age_days", "op": "lt", "value": 3 }
  ]},
  "then": { "score": 55, "reason": "CERT_MATERIAL_WEAK" } }
```

`Deny` 直接拒绝并记录理由；`Review` 进人工队列（人工只做确认，不重新打分——打分是引擎的职责，人工改分会让留痕失真）。

---

## 10. 反伪造

1. **签名不可省**：截图可 PS，Ed25519 签名不能。验真接口返回 `payload_sha256`，第三方可自行比对。
2. **编号校验位**：挡住手工伪造编号与批量扫号。
3. **验真限流**：单 IP 60 次/分，单 code 10 次/分；超限返回 429 并记录（异常模式喂给风控）。
4. **水印绑定**：导出 PDF 时嵌入 `code` 的隐写水印（页脚微小文字 + 二维码），泄露追责可定位来源。
5. **吊销即时生效**：验真接口读 `cert_projection`（已缓存），吊销事件触发缓存失效；离线件的失效只能靠页脚声明，这点必须提前跟运营讲清楚，不能承诺「可以远程销毁已发出的纸质件」。

---

## 11. 接口清单

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/v1/guilds/{id}/certificates` | 公会全部证书（分 kind，含已失效） |
| GET | `/v1/me/certificates` | 我持有的证书 |
| POST | `/v1/guilds/{id}/certificates/apply` | 申请资质证书（body: kind, materials） |
| POST | `/v1/certificates/{code}/revoke` | 吊销（负责人或管理员，必填理由） |
| POST | `/v1/certificates/{code}/renew` | 续期（生成新证书，旧的转 superseded） |
| GET | `/v1/certificates/{code}` | 登录态查看详情（含历史事件） |
| GET | `/v/{code}` | **公开验真**，无需登录 |
| GET | `/v/keys/{key_id}.pem` | 公钥下载 |
| GET | `/v1/certificates/{code}/render?format=svg\|pdf` | 导出，返回对象存储预签名 URL |
| GET/POST/PATCH | `/v1/admin/cert-templates` | 模板管理（仅管理员） |

验真接口与业务接口分域（`/v/` 前缀走独立限流与缓存策略），避免被扫描流量拖垮主站。

---

## 12. 测试清单（确定性用例）

| 用例 | 断言 |
|---|---|
| mod-37 校验位 | 1000 个生成编号全部通过；改动任一字符全部失败 |
| JCS 规范化 | 同一 snapshot 不同键序 → `payload_sha256` 相同 |
| 验签 | 篡改任一字段 → 验签失败；原样 → 通过 |
| 版本失效 | 公约 v1.2 签署、升 v1.3 → `charter` 转 `superseded`，`is_active` 为 false |
| 唯一约束 | 同 `(guild,holder,kind)` 并发签发 2 张 → 只成功 1 张（DB 约束兜底） |
| 换负责人 | 旧负责人 `office` 转 `superseded`，新负责人获发新证书 |
| 过期边界 | `now == valid_until` → `is_active` 为 false |
| 吊销后验真 | `/v/{code}` 返回 `valid:false, status:revoked`，缓存已失效 |
| 渲染幂等 | 同 `(code, template_version)` 渲染两次，字节完全一致 |

「渲染字节一致」这条要么成立要么不成立，不允许「视觉上差不多」——否则同一张证书两次导出得到不同文件，验签逻辑就会被人质疑。
