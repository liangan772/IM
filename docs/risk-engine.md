# 风控规则引擎 —— 详细设计

替代原「提案 / 投票」议事决策模块。本期不实现表决流程；若将来需要议事功能，可作为独立模块另立，不复用本引擎。

---

## 1. 定位与边界

**是什么**：一个同步、低延迟、可热更新、可解释、可回放的风险决策组件。输入一组事实（Facts），输出一个裁决（Verdict）与完整命中明细。

**不是什么**：
- 不是离线数仓打分（离线只负责产信誉分等画像，供引擎读）
- 不是工作流引擎（不做人工审批流转，只产出「建议人工复核」）
- 不是网关 WAF（不做 IP 黑白名单的 L4 拦截，L4 由边缘层做）

**部署形态：进程内库，不是独立服务。**

理由：风控位于发帖、发消息、建公会、申请证书的同步链路上。HTTP 预算是 200ms，其中风控只分到 5ms。跨进程一次 RTT 在容器网络下就是 0.5–2ms，还不算序列化与排队。规则集本身是只读快照，进程内直接内存访问，单次决策在 100µs 量级。

拆分触发条件（不提前做）：规则数 > 5000 条，或需要独立扩缩容/独立发布节奏，或需要跨语言复用（Go 网关、Python 离线）。

**调用方**：

| 调用点 | 时机 | 失败策略 |
|---|---|---|
| 发帖 / 评论 / 私信 | 写库前 | fail-closed（进 pending 复核） |
| 创建公会 / 加入公会 | 写库前 | fail-closed |
| 证书申请 | 提交后、人工前 | fail-open（转人工队列） |
| 登录 / 注册 | 签发会话前 | fail-open + 加验证码 |
| 约战 / 名单提交 | 锁定快照前 | fail-closed |

「fail-open / fail-closed」按动作不可逆性定：不可逆且对外可见的动作，出错时先挡住；可逆的（登录后能踢）放行。

---

## 2. 核心抽象

```rust
pub struct Facts {
    pub subject: Subject,          // 谁：用户 / 公会 / 证书申请人
    pub action: Action,            // 做什么：post.create / guild.join / cert.apply
    pub at: Timestamp,
    pub map: FactMap,              // 字段槽位，见 §3.2
}

pub trait RiskRule: Send + Sync {
    fn key(&self) -> RuleKey;              // (scope, id, version)
    fn priority(&self) -> u32;             // 小者先跑
    fn evaluate(&self, f: &Facts) -> Option<RuleHit>;
    fn explain(&self) -> Explanation;      // 运营看的人话 + 命中条件原文
}

pub struct RuleHit {
    pub score: i32,                        // 可正可负（白名单规则给负分）
    pub reason: ReasonCode,                // 稳定枚举，供前端映射文案
    pub evidence: Vec<Evidence>,           // 哪个字段、什么值、越了哪条线
    pub hard_deny: bool,                   // 命中即终局，不看总分
    pub stop: bool,                        // 命中即停止后续规则
}

pub struct Verdict {
    pub decision: Decision,
    pub score: i32,
    pub hits: Vec<RuleHit>,
    pub ruleset_version: u64,
    pub rules_evaluated: u16,
    pub latency_us: u32,
}

pub enum Decision { Allow, Observe, Challenge, Review, Deny }
```

五个裁决档位的语义：

| 档位 | 业务动作 |
|---|---|
| `Allow` | 直接放行，不记录明细（只计数） |
| `Observe` | 放行 + 打标（影子规则、灰度规则落在这里） |
| `Challenge` | 放行但要求二次验证（验证码、短信、设备确认） |
| `Review` | 内容/申请进待审队列，作者可见、他人不可见 |
| `Deny` | 拒绝，返回 reason code 与可申诉入口 |

`Observe` 这一档是刻意的：绝大多数规则迭代应该先观察再拦截，没有这一档，运营只能二选一（放行或误伤）。

---

## 3. 规则表达与编译

### 3.1 存储格式：JSON AST

规则存 PG，运营后台编辑，不用字符串表达式（运行时解析有注入面，且每次解析有开销）。

```json
{
  "id": "post.spam.link_farm",
  "scope": "post.create",
  "priority": 100,
  "when": { "all": [
    { "fact": "content.link_count",        "op": "gte", "value": 5 },
    { "fact": "user.account_age_hours",    "op": "lt",  "value": 24 },
    { "fact": "user.verified_kind",        "op": "eq",  "value": "" }
  ]},
  "then": { "score": 60, "reason": "SPAM_LINK_FARM" },
  "requires": ["content.link_count", "user.account_age_hours"],
  "stop": false,
  "canary_pct": 0,
  "enabled": true
}
```

支持的算子刻意做得很少：`eq/ne/gt/gte/lt/lte/in/contains/prefix/regex_safe/simhash_near`，逻辑只有 `all/any/not`。

**`requires` 字段是硬要求**：列出该规则依赖的事实字段。任一字段缺失（数据源超时、Redis 挂）时**整条规则跳过**，而不是当 0 或空串处理。把「缺省当 0」是风控系统最常见的误伤来源——Redis 一挂，`post.velocity_1m` 变成 0，所有"新号秒发"规则全部不命中，等于风控失效；而如果反过来按缺失当"无限大"，就是全员误杀。

### 3.2 字段索引化（性能关键）

字段名是字符串，每次规则求值做字符串哈希是不可接受的。启动时把 `FactSchema` 注册为定长槽位：

```rust
pub const F_LINK_COUNT:     FieldId = FieldId(7);
pub const F_ACCOUNT_HOURS:  FieldId = FieldId(12);

pub struct FactMap { slots: [Option<Value>; MAX_FIELDS] }
impl FactMap {
    #[inline] pub fn get(&self, id: FieldId) -> Option<&Value> { self.slots[id.0 as usize].as_ref() }
}
```

`MAX_FIELDS` 取 128（实测业务字段 60–80，留余量）。规则编译时把 `"content.link_count"` 解析成 `F_LINK_COUNT`，运行期是一次数组索引 + `match`，无哈希、无分配。

字段表本身入库（`risk_facts(id, name, ty, source, description)`），后台加字段不需要发版，但**只允许追加**，删字段要发版并清理引用它的规则（CI 检查）。

### 3.3 编译产物

```rust
pub struct CompiledRule {
    pub key: RuleKey,
    pub priority: u32,
    pub expr: CompiledExpr,        // 扁平指令数组，不是递归树
    pub score: i32,
    pub reason: ReasonCode,
    pub requires: SmallVec<[FieldId; 4]>,
    pub hard_deny: bool,
    pub stop: bool,
}

pub enum Instr {
    Load(FieldId),
    ConstI(i64), ConstF(f64), ConstS(SmolStr),
    Cmp(CmpOp), In(SmolStrSet), Contains(SmolStr),
    All(usize), Any(usize), Not,
    JumpIfFalse(u16),
}
```

为什么用扁平指令而不是递归闭包树：

- 递归求值是函数调用链，深树会吃栈且分支预测差；扁平指令是一次线性遍历，缓存友好。
- 指令数组可以**序列化存库**（编译一次，全机复用），启动不需要重新编译 AST。
- 指令流可以静态分析「实际依赖的字段集合」是否与 `requires` 一致，编译期就能报错，而不是线上才发现。

编译入口是纯函数，必须可测：

```rust
pub fn compile(ast: &RuleAst, schema: &FactSchema) -> Result<CompiledRule, CompileError>
```

`CompileError` 覆盖：未知字段、未声明依赖、类型不匹配（拿字符串比数字）、未知算子、正则超复杂度。

### 3.4 正则与近邻匹配

- `regex_safe` 只允许白名单构造（字面量 + `\d+` + 字符类），加载时用 `regex` crate 编译并设 `size_limit(64KB)`，超限拒绝。用户可编辑的正则一律不接受 `.*` 嵌套量词，避免 ReDoS。
- `simhash_near` 走 64 位 simhash + 汉明距离 ≤ 3，用 PG 里预存的近邻桶；引擎内只做位运算，不做图查询。

---

## 4. 决策聚合

### 4.1 阈值表

```toml
[thresholds]
observe   = 20
challenge = 45
review    = 70
deny      = 90
```

`score` 累加后落区间。三条覆盖规则：

1. 任一 `hard_deny` 命中 → 直接 `Deny`，不看分数。
2. 命中 `stop` 规则 → 终止后续求值（用于"命中白名单直接放行"这类短路）。
3. 分数有下限 `-20` 与上限 `200`，防单条规则配错把总分拉爆。

### 4.2 聚合是纯函数

```rust
pub fn aggregate(hits: &[RuleHit], th: &Thresholds) -> (Decision, i32)
```

必须无 IO、无时间、无随机。同一个 `Vec<RuleHit>` 任何时候跑都得到同一结果。这是"可复算"的前提，也是回放校验的基础。

### 4.3 解释与申诉

`Verdict.hits` 原样落库并回传给前端（脱敏后）：只给 `reason` 与「你触发了什么」的人话，不给规则 id 与阈值数字——给了就等于把风控参数泄露给攻击者。运营后台给全量，含 evidence 与规则原文。

---

## 5. 规则集快照与热更新

```rust
pub struct RuleSetSnapshot {
    pub version: u64,
    pub rules: Vec<CompiledRule>,      // 已按 priority 排序
    pub thresholds: Thresholds,
    pub compiled_at: Instant,
}

pub struct RiskEngine {
    current: ArcSwap<RuleSetSnapshot>,
    metrics: Arc<Metrics>,
}
```

**读路径（每请求）**：

```rust
pub fn decide(&self, f: &Facts) -> Verdict {
    let snap = self.current.load();          // 原子读，无锁，无引用计数开销（arc-swap）
    let mut hits = Vec::with_capacity(4);
    let mut score = 0i32;
    for r in &snap.rules {
        if !r.applies_to(&f.action) { continue; }
        if !r.satisfies_requires(&f.map) { continue; }   // 缺字段则跳过
        if let Some(h) = r.eval(f) {
            score = (score + h.score).clamp(-20, 200);
            hits.push(h);
            if h.hard_deny || h.stop { break; }
        }
    }
    let (decision, score) = aggregate(&hits, &snap.thresholds);
    Verdict { decision, score, hits, ruleset_version: snap.version, .. }
}
```

**写路径（worker，低频）**：

```
监听 risk.ruleset.published 事件（或 30s 轮询 rule_set_version）
  → 拉全量规则 + 阈值
  → compile 全部规则（任一失败则整次回滚）
  → 用 30 天样本跑回放，与上一版本 diff（新增拦截量、误伤估计）
  → Arc::new(snapshot) → current.store()
  → 落 risk_rulesets 记录 + 广播「规则已切换」
```

四条不可让步的约束：

1. **编译失败保留旧快照**，绝不 `store` 一个空规则集。空规则集等于全员放行，比报错更危险。
2. **切换是原子的**，不存在"部分新规则生效"的中间态（`ArcSwap` 一次性替换）。
3. **新版本必须带 diff 报告**才能上线：`allow→deny` 的日增量 > 基线 0.5% 时要求二次确认。
4. **回滚是切版本号**，不是重新编译（快照版本全量留存）。

---

## 6. 事实来源

七类，按获取成本排序（便宜的先算，规则按 `requires` 懒加载）：

| 类别 | 字段示例 | 来源 | 延迟预算 | 缺失策略 |
|---|---|---|---|---|
| 请求上下文 | `req.action`, `req.ip`, `req.ua`, `req.device_id` | 请求体 | 0 | 不可缺失，缺失即拒绝请求 |
| 账号画像 | `user.account_age_hours`, `user.level`, `user.violation_count`, `user.verified_kind` | PG + 本机 LRU（60s） | 200µs | 按 `requires` 跳过 |
| 速率滑窗 | `rate.post_1m`, `rate.comment_10m`, `rate.guild_join_1h` | Redis ZSET / Lua | 500µs | 跳过（见 §3.1） |
| 内容特征 | `content.len`, `content.link_count`, `content.simhash`, `content.terms` | 进程内计算 | 300µs | 仅内容类动作必填 |
| 关系与组织 | `guild.age_days`, `guild.member_count`, `guild.owner_certified` | PG + 缓存 | 300µs | 跳过 |
| 信誉分 | `rep.score`, `rep.tier` | 离线任务每日写回 | 0（只读缓存） | 缺失时置 `None`，不用默认分 |
| 外部风险 | `ip.risk_level`, `device.blacklisted` | 本地库（每日同步） | 100µs | 跳过 |

**总预算**：`decide()` 的 p99 目标 2ms，全部事实获取 + 规则求值。实测若 PG 命中 LRU，通常 200–400µs。

---

## 7. 存储

```sql
risk_facts(id smallint pk, name text unique, ty text, source text, description text, active bool);

risk_rules(
  id uuid pk, scope text, key citext, priority int, version int,
  expr jsonb, score int, reason text,
  hard_deny bool default false, stop bool default false,
  canary_pct int default 0, enabled bool default true,
  requires text[], note text, updated_by uuid, updated_at timestamptz,
  unique(scope, key, version)
);

risk_rulesets(
  version bigserial pk, rule_keys text[], thresholds jsonb,
  diff jsonb, published_by uuid, published_at timestamptz, note text
);

risk_decisions(
  id bigint generated always as identity, trace_id uuid,
  subject_type text, subject_id uuid, action text,
  facts jsonb, hits jsonb, score int, decision text,
  ruleset_version bigint, latency_us int, created_at timestamptz
) PARTITION BY RANGE (created_at);
```

- `risk_decisions` 按月分区，热数据 30 天，抽样 1% 保留 12 个月供回放；全量落对象存储（Parquet）供离线分析。
- `risk_rules` 保留全部版本（不 UPDATE 覆盖），运营改规则 = 插新版本 + 发布新 ruleset。历史决策永远能对应到当时的规则原文。
- 索引：`(action, created_at)`、`(subject_id, created_at)`、`(decision) WHERE decision IN ('Deny','Review')`。

---

## 8. 回放与灰度

### 8.1 回放器

```rust
pub fn replay(snap: &RuleSetSnapshot, facts: &[Facts]) -> Vec<Verdict>
```

纯函数。上线前必跑三个集合：

1. **历史 30 天全量决策样本**（抽样 10 万条）：输出决策分布 diff。
2. **误伤样本集**：人工标注的「应该放行」样本 500 条，新规则集不得使其中任一条变为 `Deny`；变了就必须给理由。
3. **攻击样本集**：历史确认的 spam/刷号/伪造证书样本 300 条，命中率不得下降。

CI 里跑 1 与 2 的简化版（各 500 条 fixture），全绿才允许合入规则变更。

### 8.2 灰度

- `canary_pct = 0` → 全量生效
- `1..=99` → 按 `xxh3(trace_id) % 100 < canary_pct` 生效
- `-1` → 影子模式：规则照跑，`hit` 记录，但分数不参与聚合（决策不变）

影子模式是规则上线的默认状态，跑满 24h 且 `hit` 分布符合预期才转正。这一条写进运营 SOP，不靠自觉。

### 8.3 一致性校验

每日定时任务：随机抽 1 万条历史决策，用当时 `ruleset_version` 重算，比对 `decision/score/hits`。不一致即 P1（说明事实快照没存全，或者有非确定性代码混进了引擎）。

---

## 9. 降级与熔断

| 故障 | 行为 |
|---|---|
| 规则编译失败 | 保留旧快照 + 告警 |
| 事实源超时（> 1ms） | 该字段置 `None`，依赖它的规则按 `requires` 跳过 |
| 引擎 panic | 在 task 边界 catch，返回 `Observe` + P1 告警 |
| 规则求值超时（单条 > 200µs） | 中断该规则，记 `RULE_TIMEOUT`，累计 10 次自动降级为 disabled 并告警 |
| Redis 全挂 | 速率类规则全部跳过，其余照跑；同时边缘层限流接管（更粗但可用） |

「引擎 panic 返回 Observe」是刻意选的：风控挂掉时宁可放行并被记录，也不要整站 500。但 `Deny` 类硬规则（违法内容库）在引擎不可用时由内容审核的独立前置检查兜底，不依赖引擎。

---

## 10. 性能目标与验证

| 指标 | 目标 | 验证方式 |
|---|---|---|
| `decide()` p50 / p99 | 300µs / 2ms（200 条规则，事实命中 LRU） | criterion 基准 + 线上直方图 |
| 单核吞吐 | ≥ 20k decide/s | criterion |
| 快照切换 | 原子、零请求失败 | 压测中每 10s 切一次版本，错误率须为 0 |
| 回放一致率 | 100% | 每日抽样重算 |
| 规则编译 | 2000 条 < 200ms | CI 基准 |

基准测试必须用真实规则集规模（不是 5 条玩具规则）。规则条数从 200 涨到 2000 时，p99 应从 2ms 涨到约 6ms——若呈超线性增长，说明某条规则在做 O(n) 扫描（如 `simhash_near` 退化成全表比对），必须定位。

---

## 11. 与其余模块的接口

```rust
// 发帖
let v = risk.decide(&facts_for_post(&user, &draft, &req))?;
match v.decision {
    Deny    => return Err(ApiError::RiskDenied { reason: v.public_reason() }),
    Review  => persist_as_pending(&draft, &v),
    Challenge => require_captcha_then_retry(),
    _       => persist_published(&draft),
}
```

- 决策落库与业务写入**同一个事务**（`risk_decisions` 与 `posts` 一起提交），保证「线上有帖子、库里有决策」不会错位。
- `trace_id` 贯穿 HTTP → 决策记录 → 事件，便于运营按 trace 还原现场。

---

## 12. 规则示例集（首批 30 条的建议构成）

| 作用域 | 规则 | 分数 | 说明 |
|---|---|---|---|
| `post.create` | 新号 + 多链接 | 60 | §3.1 示例 |
| `post.create` | 近 10 分钟同 simhash 重复 ≥3 | 70 | 搬运/灌水 |
| `post.create` | 命中违法词库 | hard_deny | 不进评分，直接拒 |
| `post.create` | 已认证 + 账号 > 30 天 | -10 | 白名单，降分 |
| `comment.create` | 1 分钟内 > 20 条 | 50 | 刷屏 |
| `dm.send` | 收件人 1 小时内被同一发送者骚扰举报 ≥2 | 65 | 骚扰 |
| `guild.create` | 账号 < 24h 且无认证 | 70 | 建号即建国 |
| `guild.join` | 1 小时内申请 > 10 个公会 | 55 | 批量占坑 |
| `cert.apply` | 材料中公会名与库内不一致 | hard_deny | 伪造 |
| `cert.apply` | 公会成立 < 7 天 | 40 | 资质不足，转人工 |
| `match.declare` | 对方负责人无有效职务证书 | 80 | 章程 gate |
| `auth.login` | 异地 + 新设备 + 失败 3 次 | 50 | 转验证码 |

规则不是越多越好：首批 30 条覆盖 80% 的滥用模式即可，靠 `Observe` 档先观察两周再调阈值。
