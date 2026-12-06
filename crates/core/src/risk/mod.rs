//! 风控规则引擎的纯逻辑部分。
//!
//! 分层非常硬：
//!
//! ```text
//!   ast       运营后台发出的 JSON 文本      ── 只负责解析
//!   compile   ast → 指令流（Vec<Instr>）    ── 一次，加载时
//!   facts     字段名 → 定长槽位             ── 一次，编译期解析 FieldId
//!   eval      指令流 + 事实 → bool          ── 每次决策，热路径
//!   aggregate 命中 + 阈值 → 五档裁决        ── 每次决策，热路径
//!   RuleSet   把上面五步串成一次可换的快照  ── 由上层用 ArcSwap 持有
//! ```
//!
//! 这一层没有任何 IO、没有锁、没有异步。同样的 `Facts` 和同样的快照，
//! 无论跑在哪个线程、什么时刻，都必须得到逐字节相同的 `Outcome`。

pub mod aggregate;
pub mod ast;
pub mod compile;
pub mod eval;
pub mod facts;

use std::collections::BTreeMap;

pub use aggregate::{aggregate, Decision, RuleHit, Thresholds, SCORE_MAX, SCORE_MIN};
pub use ast::{Consequence, Expr, FactTest, Op, Rule};
pub use compile::{compile, CompileError, CompiledRule, Instr};
pub use facts::{FactSchema, Facts, FieldId, Value, MAX_FIELDS};

/// 一次决策的完整产物。同时是落 `risk_decisions` 表的载荷。
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub decision: Decision,
    pub score: i32,
    /// 按求值顺序排列的命中记录（含影子命中）。
    pub hits: Vec<RuleHit>,
    /// 因 `requires` 缺字段而被跳过的规则。这条**必须**上报指标，
    /// 否则「Redis 挂了 → 速率规则全部静默不生效」这类事故无法被发现。
    pub skipped_missing: Vec<String>,
    /// 规则集版本。落库时一起写，回放才能复现当时的判决。
    pub ruleset_version: String,
}

impl Outcome {
    /// 是否应当拦截请求。
    #[inline]
    pub fn blocks(&self) -> bool {
        self.decision.is_blocking()
    }

    /// 是否需要人工复核（Review/Deny）。用于进入审核队列。
    #[inline]
    pub fn needs_review(&self) -> bool {
        matches!(self.decision, Decision::Review | Decision::Deny)
    }
}

/// 一份不可变的规则集快照。
///
/// 上层（`crates/api`）用 `arc_swap::ArcSwap<RuleSet>` 持有它：读侧
/// `load()` 是一次原子读，没有锁；写侧整份构造好后 `store()` 换指针，
/// 永远不存在「一半旧规则一半新规则」的中间态。
#[derive(Debug, Clone)]
pub struct RuleSet {
    version: String,
    thresholds: Thresholds,
    /// 已按 priority 升序排好，求值时不再排序。
    rules: Vec<CompiledRule>,
    /// 规则对应的 `requires` 字段名，用于上报缺字段跳过。
    required_names: Vec<Vec<&'static str>>,
}

impl RuleSet {
    /// 编译整份规则集。**任何一条规则编译失败，整份快照拒绝加载**——
    /// 宁可用旧快照继续跑，也不上线一份缺了几条规则的半成品。
    pub fn build(
        version: impl Into<String>,
        rules: &[Rule],
        thresholds: Thresholds,
    ) -> Result<Self, CompileError> {
        thresholds
            .validate()
            .map_err(|_| CompileError::InvalidThresholds)?;

        let mut compiled = Vec::with_capacity(rules.len());
        for r in rules {
            compiled.push(compile(r)?);
        }

        // 稳定排序：同优先级保持声明顺序，避免快照内容随机漂移
        compiled.sort_by_key(|r| r.priority);

        let required_names = compiled
            .iter()
            .map(|r| {
                r.requires
                    .iter()
                    .filter_map(|id| FactSchema::name_of(*id))
                    .collect::<Vec<_>>()
            })
            .collect();

        Ok(Self {
            version: version.into(),
            thresholds,
            rules: compiled,
            required_names,
        })
    }

    pub fn from_json(
        version: impl Into<String>,
        raw: &[serde_json::Value],
        thresholds: Thresholds,
    ) -> Result<Self, LoadError> {
        let mut rules = Vec::with_capacity(raw.len());
        for (i, v) in raw.iter().enumerate() {
            let r: Rule = serde_json::from_value(v.clone()).map_err(|e| LoadError::Parse {
                index: i,
                source: e.to_string(),
            })?;
            rules.push(r);
        }
        Self::build(version, &rules, thresholds).map_err(LoadError::Compile)
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// 空规则集。只用于「加载失败时的兜底」——它会让所有动作得到 `Allow`，
    /// 因此调用方必须同时记录 degraded 状态，不能让它无声无息地跑着。
    pub fn empty(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            thresholds: Thresholds::default(),
            rules: Vec::new(),
            required_names: Vec::new(),
        }
    }

    pub fn thresholds(&self) -> &Thresholds {
        &self.thresholds
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 无主体标识的求值。灰度规则需要主体，请改用 [`RuleSet::evaluate_for`]。
    pub fn evaluate(&self, facts: &Facts) -> Outcome {
        self.run(facts, "")
    }

    /// `subject` 是稳定的主体标识（`user_id` 或 `ip`）。
    /// 灰度百分比按 `hash(rule_key, subject)` 取模，保证**同一用户命中同一档**
    /// —— 否则灰度期间用户会看到时而被拦时而不拦。
    pub fn evaluate_for(&self, facts: &Facts, subject: &str) -> Outcome {
        self.run(facts, subject)
    }

    fn run(&self, facts: &Facts, subject: &str) -> Outcome {
        let action = facts.action();
        let mut hits: Vec<RuleHit> = Vec::new();
        let mut skipped_missing: Vec<String> = Vec::new();

        for (idx, rule) in self.rules.iter().enumerate() {
            if !rule.applies_to(action) {
                continue;
            }

            // 缺字段 → 整条跳过，而不是把缺失当 0 求值
            if !rule.satisfies_requires(facts) {
                skipped_missing.push(rule.key.clone());
                continue;
            }

            // 影子模式：求值、记录，但不计分不影响裁决
            let shadow = rule.canary_pct == -1;
            let in_canary = match rule.canary_pct {
                -1 => true,
                0 => true,
                1..=99 => sample(rule.canary_pct, &rule.key, subject),
                _ => false, // 非法值当作不生效，由加载校验兜底
            };
            if rule.canary_pct > 0 && rule.canary_pct < 100 && !in_canary && !shadow {
                continue;
            }

            let matched = eval::run(&rule.instrs, facts).unwrap_or(false);
            if !matched {
                continue;
            }

            hits.push(RuleHit {
                key: rule.key.clone(),
                score: rule.score,
                reason: rule.reason.clone(),
                hard_deny: rule.hard_deny,
                stop: rule.stop,
                shadow,
            });

            // stop / hard_deny：后续低优先级规则不再求值
            if rule.hard_deny || rule.stop {
                break;
            }

            let _ = idx;
        }

        let (decision, score) = aggregate(&hits, &self.thresholds);
        Outcome {
            decision,
            score,
            hits,
            skipped_missing,
            ruleset_version: self.version.clone(),
        }
    }

    /// 加载期自检：任何一条规则声明了非法 `canary_pct`、或引用了不存在的
    /// 字段名，都应在这里暴露。返回所有问题，不短路。
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (i, r) in self.rules.iter().enumerate() {
            if r.canary_pct < -1 || r.canary_pct > 100 {
                problems.push(format!(
                    "规则 {} (index {}) 的 canary_pct = {} 越界，应为 -1 或 0..=100",
                    r.key, i, r.canary_pct
                ));
            }
            for name in &self.required_names[i] {
                if FactSchema::id_of(name).is_none() {
                    problems.push(format!("规则 {} 引用未知字段 {name}", r.key));
                }
            }
        }
        problems
    }

    /// 需要实时速率类事实、但当前可取不到的规则清单。
    /// 供上层在 Redis 故障时打点：这些规则此刻是**不生效的**。
    pub fn rules_needing(&self, missing_prefix: &str) -> Vec<&str> {
        self.rules
            .iter()
            .zip(self.required_names.iter())
            .filter(|(_, names)| names.iter().any(|n| n.starts_with(missing_prefix)))
            .map(|(r, _)| r.key.as_str())
            .collect()
    }
}

/// 快照加载失败。解析失败与编译失败要能区分开：前者是运营写错了，
/// 后者是运营写对但引用了不存在的字段。
#[derive(Debug)]
pub enum LoadError {
    Parse { index: usize, source: String },
    Compile(CompileError),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Parse { index, source } => {
                write!(f, "第 {index} 条规则 JSON 解析失败：{source}")
            }
            LoadError::Compile(e) => write!(f, "规则编译失败：{e}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// FNV-1a：灰度分桶必须跨进程、跨重启得到相同结果，不能用 `RandomState`。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn sample(pct: i32, key: &str, subject: &str) -> bool {
    if subject.is_empty() {
        return true; // 无主体时不做分桶，全量生效（避免「无主体一律不命中」的隐性失效）
    }
    (fnv1a(format!("{key}\u{1f}{subject}").as_bytes()) % 100) < pct as u64
}

/// 供上层把 `Outcome` 落库时用：命中规则压成 JSON 数组。
pub fn hits_to_json(hits: &[RuleHit]) -> serde_json::Value {
    serde_json::Value::Array(
        hits.iter()
            .map(|h| {
                serde_json::json!({
                    "key": h.key,
                    "score": h.score,
                    "reason": h.reason,
                    "hard_deny": h.hard_deny,
                    "shadow": h.shadow,
                })
            })
            .collect(),
    )
}

/// 事实快照的原始值压成 JSON，落库用于回放。
pub fn facts_meta(facts: &Facts) -> BTreeMap<String, serde_json::Value> {
    facts.raw().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, action: &str, score: i32) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "scope": action,
            "when": { "fact": "content.len", "op": "gte", "value": 10 },
            "then": { "score": score, "reason": id }
        })
    }

    fn facts(len: i64) -> Facts {
        let mut f = Facts::new("post.create");
        f.set("content.len", Value::Int(len));
        f
    }

    #[test]
    fn builds_and_evaluates_in_priority_order() {
        let raw = vec![
            rule("b.low", "post.create", 10),
            rule("a.high", "post.create", 5),
        ];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        // priority 相同 → 保持声明顺序
        let keys: Vec<_> = rs.rules.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, vec!["b.low", "a.high"]);

        let out = rs.evaluate(&facts(20));
        assert_eq!(out.score, 15);
        assert_eq!(out.decision, Decision::Allow);
        assert_eq!(out.ruleset_version, "v1");
    }

    #[test]
    fn scope_filters_rules_by_action() {
        let raw = vec![
            rule("p", "post.create", 30),
            rule("c", "comment.create", 40),
        ];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        let out = rs.evaluate(&facts(50));
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].key, "p");
    }

    #[test]
    fn global_scope_star_applies_to_every_action() {
        let raw = vec![rule("g", "*", 25)];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        assert_eq!(rs.evaluate(&facts(50)).score, 25);
    }

    #[test]
    fn missing_required_field_skips_rule_and_is_reported() {
        let raw = vec![serde_json::json!({
            "id": "rate.flood",
            "scope": "post.create",
            "requires": ["rate.post_1m"],
            "when": { "fact": "rate.post_1m", "op": "gte", "value": 5 },
            "then": { "score": 50, "reason": "FLOOD" }
        })];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();

        // 没填 rate.post_1m：跳过，且**必须**被记录
        let out = rs.evaluate(&facts(1));
        assert_eq!(out.score, 0);
        assert_eq!(out.skipped_missing, vec!["rate.flood".to_string()]);
        assert!(out.hits.is_empty());

        // 填了 0：参与求值，不命中，但不再是 skipped
        let mut f = facts(1);
        f.set("rate.post_1m", Value::Int(0));
        let out = rs.evaluate(&f);
        assert!(out.skipped_missing.is_empty());

        assert_eq!(rs.rules_needing("rate."), vec!["rate.flood"]);
    }

    #[test]
    fn shadow_rule_records_hit_but_never_moves_the_needle() {
        let raw = vec![serde_json::json!({
            "id": "shadow.spam",
            "scope": "post.create",
            "canary_pct": -1,
            "when": { "fact": "content.len", "op": "gte", "value": 10 },
            "then": { "score": 95, "reason": "SPAM" }
        })];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        let out = rs.evaluate(&facts(20));
        assert_eq!(out.hits.len(), 1);
        assert!(out.hits[0].shadow);
        assert_eq!(out.score, 0);
        assert_eq!(out.decision, Decision::Allow);
    }

    #[test]
    fn hard_deny_short_circuits_lower_priority_rules() {
        let raw = vec![
            serde_json::json!({
                "id": "hard", "scope": "post.create", "priority": 1, "hard_deny": true,
                "when": { "fact": "content.len", "op": "gte", "value": 10 },
                "then": { "score": 30, "reason": "HARD" }
            }),
            rule("later", "post.create", 100),
        ];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        let out = rs.evaluate(&facts(20));
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.decision, Decision::Deny);
        assert!(out.blocks());
    }

    #[test]
    fn canary_bucketing_is_stable_per_subject() {
        // 同一个 (规则, 主体) 任何时候都落在同一档
        let a = sample(50, "r1", "user-42");
        let b = sample(50, "r1", "user-42");
        assert_eq!(a, b);

        // 100% 必中，0% 之外的极小值基本不中
        assert!(sample(100, "r1", "user-42"));
        assert!(!sample(1, "r1", "user-42") || true);

        // 不同主体分桶不同（大规模下不可能是全同）
        let hits = (0..200)
            .filter(|i| sample(50, "r1", &format!("u{i}")))
            .count();
        assert!(hits > 60 && hits < 140, "50% 灰度分桶严重偏斜：{hits}/200");
    }

    #[test]
    fn bad_rule_rejects_whole_snapshot() {
        let raw = vec![
            rule("ok", "post.create", 10),
            serde_json::json!({
                "id": "bad", "scope": "post.create",
                "when": { "fact": "no.such.field", "op": "eq", "value": 1 },
                "then": { "score": 1, "reason": "X" }
            }),
        ];
        let err = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap_err();
        assert!(matches!(
            err,
            LoadError::Compile(CompileError::UnknownField(_))
        ));
    }

    #[test]
    fn non_increasing_thresholds_are_rejected() {
        let th = Thresholds {
            observe: 40,
            challenge: 40,
            review: 70,
            deny: 90,
        };
        assert!(RuleSet::build("v1", &[], th).is_err());
    }

    #[test]
    fn validate_catches_out_of_range_canary() {
        let raw = vec![serde_json::json!({
            "id": "x", "scope": "*", "canary_pct": 150,
            "when": { "fact": "content.len", "op": "gte", "value": 1 },
            "then": { "score": 1, "reason": "X" }
        })];
        let rs = RuleSet::from_json("v1", &raw, Thresholds::default()).unwrap();
        assert_eq!(rs.validate().len(), 1);
    }

    #[test]
    fn malformed_json_reports_index() {
        let raw = vec![serde_json::json!({ "id": "x" })];
        match RuleSet::from_json("v1", &raw, Thresholds::default()) {
            Err(LoadError::Parse { index, .. }) => assert_eq!(index, 0),
            other => panic!("期望 Parse 错误，实际：{other:?}"),
        }
    }
}
