//! 规则 DSL 的 AST。运营后台存的 JSON 直接反序列化成这里。

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Contains,
    Prefix,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactTest {
    pub fact: String,
    pub op: Op,
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Expr {
    All { all: Vec<Expr> },
    Any { any: Vec<Expr> },
    Not { not: Box<Expr> },
    Fact(FactTest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consequence {
    pub score: i32,
    pub reason: String,
}

fn default_priority() -> u32 {
    100
}

/// 一条规则的完整定义（未编译）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub scope: String,
    #[serde(default = "default_priority")]
    pub priority: u32,
    pub when: Expr,
    #[serde(rename = "then")]
    pub then: Consequence,
    /// 显式声明的依赖字段。留空则由 `when` 推导。
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub stop: bool,
    #[serde(default)]
    pub hard_deny: bool,
    /// 0 = 全量；1..=99 = 灰度百分比；-1 = 影子模式（只记录，不影响决策）。
    #[serde(default)]
    pub canary_pct: i32,
    #[serde(default)]
    pub note: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_any_not_and_fact() {
        let raw = serde_json::json!({
            "id": "post.spam.link_farm",
            "scope": "post.create",
            "priority": 100,
            "when": { "all": [
                { "fact": "content.link_count",     "op": "gte", "value": 5 },
                { "fact": "user.account_age_hours", "op": "lt",  "value": 24 },
                { "not": { "fact": "user.verified_kind", "op": "eq", "value": "" } }
            ]},
            "then": { "score": 60, "reason": "SPAM_LINK_FARM" }
        });
        let r: Rule = serde_json::from_value(raw).expect("should parse");
        assert_eq!(r.id, "post.spam.link_farm");
        assert_eq!(r.then.score, 60);
        assert_eq!(r.canary_pct, 0);
        assert!(!r.hard_deny);
    }

    #[test]
    fn parses_any_and_in_operator() {
        let raw = serde_json::json!({
            "id": "x", "scope": "cert.apply",
            "when": { "any": [
                { "fact": "cert.kind", "op": "in", "value": ["office", "qualification"] }
            ]},
            "then": { "score": 10, "reason": "R" }
        });
        assert!(serde_json::from_value::<Rule>(raw).is_ok());
    }

    #[test]
    fn unknown_operator_is_a_parse_error() {
        let raw = serde_json::json!({
            "id": "x", "scope": "s",
            "when": { "fact": "content.len", "op": "roughly", "value": 1 },
            "then": { "score": 1, "reason": "R" }
        });
        assert!(serde_json::from_value::<Rule>(raw).is_err());
    }
}
