//! 事实槽位：字段名 → 定长索引。
//!
//! 规则求值的热路径上不允许做字符串哈希，因此字段名在编译期解析成
//! `FieldId`，运行时只是一次数组索引。字段表**只允许追加**，
//! 删除字段必须同时清理引用它的规则（否则编译会报 UnknownField）。

use serde_json::Value as Json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId(pub u16);

pub const MAX_FIELDS: usize = 128;

pub struct FactSchema;

impl FactSchema {
    /// 全字段表。与 `docs/risk-engine.md` §6 的七类事实来源一一对应。
    pub const NAMES: &'static [&'static str] = &[
        "req.action",
        "req.ip",
        "req.ua",
        "req.device_id",
        "user.account_age_hours",
        "user.level",
        "user.violation_count",
        "user.verified_kind",
        "rate.post_1m",
        "rate.comment_10m",
        "rate.guild_join_1h",
        "content.len",
        "content.link_count",
        "content.simhash",
        "content.terms",
        "guild.age_days",
        "guild.member_count",
        "guild.owner_certified",
        "rep.score",
        "rep.tier",
        "ip.risk_level",
        "device.blacklisted",
        "cert.kind",
        "cert.material_name_match",
        "cert.duplicate_owner",
        // 以下为追加字段。字段表只允许追加：追加不影响既有 FieldId，
        // 删除会让引用它的规则在编译期报 UnknownField（这是刻意的）。
        "rate.msg_1m",
        "rate.msg_10s",
    ];

    pub fn id_of(name: &str) -> Option<FieldId> {
        Self::NAMES
            .iter()
            .position(|n| *n == name)
            .map(|i| FieldId(i as u16))
    }

    pub fn name_of(id: FieldId) -> Option<&'static str> {
        Self::NAMES.get(id.0 as usize).copied()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl Value {
    pub fn from_json(v: &Json) -> Self {
        match v {
            Json::Null => Value::Null,
            Json::Bool(b) => Value::Bool(*b),
            Json::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::Int(i)
                } else {
                    Value::Float(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            Json::String(s) => Value::Str(s.clone()),
            other => Value::Str(other.to_string()),
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// 一次决策的输入。
#[derive(Debug, Clone)]
pub struct Facts {
    action: String,
    slots: Vec<Option<Value>>,
    /// 原始键值，仅用于落库与排障，不参与求值。
    raw: BTreeMap<String, Json>,
}

impl Facts {
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            slots: vec![None; MAX_FIELDS],
            raw: BTreeMap::new(),
        }
    }

    pub fn action(&self) -> &str {
        &self.action
    }

    /// 设置字段。返回 false 表示字段不在 schema 中（调用方应视为埋点错误）。
    pub fn set(&mut self, name: &str, value: Value) -> bool {
        match FactSchema::id_of(name) {
            Some(id) => {
                self.slots[id.0 as usize] = Some(value);
                true
            }
            None => false,
        }
    }

    pub fn set_json(&mut self, name: &str, value: &Json) -> bool {
        self.set(name, Value::from_json(value))
    }

    #[inline]
    pub fn get(&self, id: FieldId) -> Option<&Value> {
        self.slots[id.0 as usize].as_ref()
    }

    #[inline]
    pub fn has(&self, id: FieldId) -> bool {
        self.slots[id.0 as usize].is_some()
    }

    pub fn raw(&self) -> &BTreeMap<String, Json> {
        &self.raw
    }

    pub fn record_raw(&mut self, name: &str, value: Json) {
        self.raw.insert(name.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_fields_resolve_to_stable_slots() {
        let a = FactSchema::id_of("user.account_age_hours").unwrap();
        let b = FactSchema::id_of("user.account_age_hours").unwrap();
        assert_eq!(a, b);
        assert_eq!(FactSchema::name_of(a).unwrap(), "user.account_age_hours");
    }

    #[test]
    fn unknown_field_is_rejected_not_silently_ignored() {
        assert!(FactSchema::id_of("user.nonexistent").is_none());
        let mut f = Facts::new("post.create");
        assert!(!f.set("user.nonexistent", Value::Int(1)));
    }

    #[test]
    fn missing_field_differs_from_zero() {
        // 这是风控「静默失效」的核心防线：缺字段 != 0
        let mut f = Facts::new("post.create");
        let id = FactSchema::id_of("rate.post_1m").unwrap();
        assert!(!f.has(id));
        assert!(f.get(id).is_none());

        f.set("rate.post_1m", Value::Int(0));
        assert!(f.has(id));
        assert_eq!(f.get(id), Some(&Value::Int(0)));
    }

    #[test]
    fn json_values_map_to_typed_values() {
        assert_eq!(Value::from_json(&serde_json::json!(3)), Value::Int(3));
        assert_eq!(
            Value::from_json(&serde_json::json!("x")),
            Value::Str("x".into())
        );
        assert_eq!(
            Value::from_json(&serde_json::json!(true)),
            Value::Bool(true)
        );
        assert_eq!(Value::from_json(&serde_json::json!(null)), Value::Null);
    }
}
