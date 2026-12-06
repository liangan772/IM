//! AST → 指令流。编译是纯函数，失败必须整条规则拒绝，不允许「部分生效」。

use super::ast::{Expr, Op, Rule};
use super::facts::{FactSchema, FieldId, Value};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq)]
pub enum Instr {
    Load(FieldId),
    Const(Value),
    Cmp(Op),
    In(Vec<String>),
    Contains,
    Prefix,
    Not,
    /// 弹出栈顶布尔值；为 false 时跳转（相对偏移）。
    JumpIfFalse(u16),
    /// 弹出栈顶布尔值；为 true 时跳转（相对偏移）。
    JumpIfTrue(u16),
    Jump(u16),
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum CompileError {
    #[error("未知事实字段：{0}")]
    UnknownField(String),
    #[error("规则 when 为空")]
    Empty,
    #[error("字段 {field} 的取值类型与算子 {op:?} 不匹配")]
    ValueTypeMismatch { field: String, op: Op },
    #[error("in 算子的取值必须是字符串数组")]
    InNeedsStringArray,
    #[error("指令数超限（单条规则不得超过 65535 条指令）")]
    TooManyInstructions,
    #[error("阈值必须严格递增")]
    InvalidThresholds,
}

#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub key: String,
    pub scope: String,
    pub priority: u32,
    pub instrs: Vec<Instr>,
    pub score: i32,
    pub reason: String,
    pub requires: Vec<FieldId>,
    pub hard_deny: bool,
    pub stop: bool,
    pub canary_pct: i32,
}

impl CompiledRule {
    /// scope 精确匹配动作名，`*` 表示全局规则。
    pub fn applies_to(&self, action: &str) -> bool {
        self.scope == "*" || self.scope == action
    }

    /// 依赖字段是否齐全。缺任一字段 → 整条规则跳过（不是当 0）。
    pub fn satisfies_requires(&self, facts: &super::facts::Facts) -> bool {
        self.requires.iter().all(|id| facts.has(*id))
    }
}

pub fn compile(rule: &Rule) -> Result<CompiledRule, CompileError> {
    let mut instrs = Vec::with_capacity(8);
    let mut fields: Vec<FieldId> = Vec::new();
    emit(&rule.when, &mut instrs, &mut fields)?;

    if instrs.len() > u16::MAX as usize {
        return Err(CompileError::TooManyInstructions);
    }

    // 显式声明的依赖必须合法，并与实际读取的字段取并集
    let mut requires = fields.clone();
    for name in &rule.requires {
        let id = FactSchema::id_of(name).ok_or_else(|| CompileError::UnknownField(name.clone()))?;
        if !requires.contains(&id) {
            requires.push(id);
        }
    }

    Ok(CompiledRule {
        key: rule.id.clone(),
        scope: rule.scope.clone(),
        priority: rule.priority,
        instrs,
        score: rule.then.score,
        reason: rule.then.reason.clone(),
        requires,
        hard_deny: rule.hard_deny,
        stop: rule.stop,
        canary_pct: rule.canary_pct,
    })
}

fn emit(expr: &Expr, out: &mut Vec<Instr>, fields: &mut Vec<FieldId>) -> Result<(), CompileError> {
    match expr {
        Expr::All { all } => {
            if all.is_empty() {
                out.push(Instr::Const(Value::Bool(true)));
                return Ok(());
            }
            let mut jumps = Vec::new();
            for e in &all[..all.len() - 1] {
                emit(e, out, fields)?;
                jumps.push(out.len());
                out.push(Instr::JumpIfFalse(0));
            }
            emit(&all[all.len() - 1], out, fields)?;
            let jmp_end = out.len();
            out.push(Instr::Jump(0));

            let false_at = out.len();
            out.push(Instr::Const(Value::Bool(false)));
            let end = out.len();

            for p in jumps {
                out[p] = Instr::JumpIfFalse(rel(p, false_at));
            }
            out[jmp_end] = Instr::Jump(rel(jmp_end, end));
        }
        Expr::Any { any } => {
            if any.is_empty() {
                out.push(Instr::Const(Value::Bool(false)));
                return Ok(());
            }
            let mut jumps = Vec::new();
            for e in &any[..any.len() - 1] {
                emit(e, out, fields)?;
                jumps.push(out.len());
                out.push(Instr::JumpIfTrue(0));
            }
            emit(&any[any.len() - 1], out, fields)?;
            let jmp_end = out.len();
            out.push(Instr::Jump(0));

            let true_at = out.len();
            out.push(Instr::Const(Value::Bool(true)));
            let end = out.len();

            for p in jumps {
                out[p] = Instr::JumpIfTrue(rel(p, true_at));
            }
            out[jmp_end] = Instr::Jump(rel(jmp_end, end));
        }
        Expr::Not { not } => {
            emit(not, out, fields)?;
            out.push(Instr::Not);
        }
        Expr::Fact(t) => {
            let id = FactSchema::id_of(&t.fact)
                .ok_or_else(|| CompileError::UnknownField(t.fact.clone()))?;
            if !fields.contains(&id) {
                fields.push(id);
            }
            out.push(Instr::Load(id));

            match t.op {
                Op::Eq | Op::Ne | Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
                    if t.value.is_array() || t.value.is_object() || t.value.is_null() {
                        return Err(CompileError::ValueTypeMismatch {
                            field: t.fact.clone(),
                            op: t.op,
                        });
                    }
                    out.push(Instr::Const(Value::from_json(&t.value)));
                    out.push(Instr::Cmp(t.op));
                }
                Op::In => {
                    let arr = t.value.as_array().ok_or(CompileError::InNeedsStringArray)?;
                    let mut set = Vec::with_capacity(arr.len());
                    for v in arr {
                        set.push(
                            v.as_str()
                                .ok_or(CompileError::InNeedsStringArray)?
                                .to_string(),
                        );
                    }
                    out.push(Instr::In(set));
                }
                Op::Contains | Op::Prefix => {
                    let s = t
                        .value
                        .as_str()
                        .ok_or(CompileError::InNeedsStringArray)?
                        .to_string();
                    out.push(Instr::Const(Value::Str(s)));
                    out.push(if t.op == Op::Contains {
                        Instr::Contains
                    } else {
                        Instr::Prefix
                    });
                }
            }
        }
    }
    Ok(())
}

fn rel(from: usize, to: usize) -> u16 {
    to.saturating_sub(from).min(u16::MAX as usize) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::facts::Facts;

    fn raw(v: serde_json::Value) -> Rule {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn unknown_field_fails_compilation() {
        let r = raw(serde_json::json!({
            "id":"x","scope":"s",
            "when":{"fact":"nope","op":"eq","value":1},
            "then":{"score":1,"reason":"R"}
        }));
        match compile(&r) {
            Err(CompileError::UnknownField(f)) => assert_eq!(f, "nope"),
            other => panic!("期望 UnknownField，实际：{other:?}"),
        }
    }

    #[test]
    fn requires_are_derived_from_expression() {
        let r = raw(serde_json::json!({
            "id":"x","scope":"s",
            "when":{"all":[
                {"fact":"content.len","op":"gt","value":10},
                {"fact":"user.level","op":"gte","value":3}
            ]},
            "then":{"score":1,"reason":"R"}
        }));
        let c = compile(&r).unwrap();
        assert_eq!(c.requires.len(), 2);
        assert!(c
            .requires
            .contains(&FactSchema::id_of("content.len").unwrap()));
    }

    #[test]
    fn declared_requires_are_merged() {
        let r = raw(serde_json::json!({
            "id":"x","scope":"s",
            "when":{"fact":"content.len","op":"gt","value":10},
            "requires":["user.level","content.len"],
            "then":{"score":1,"reason":"R"}
        }));
        let c = compile(&r).unwrap();
        assert_eq!(c.requires.len(), 2, "重复项必须去重");
    }

    #[test]
    fn scope_matching_supports_wildcard() {
        let r = raw(serde_json::json!({
            "id":"x","scope":"*",
            "when":{"fact":"content.len","op":"gt","value":1},
            "then":{"score":1,"reason":"R"}
        }));
        let c = compile(&r).unwrap();
        assert!(c.applies_to("post.create"));
        assert!(c.applies_to("anything.else"));
    }

    #[test]
    fn missing_required_field_blocks_evaluation() {
        let r = raw(serde_json::json!({
            "id":"x","scope":"post.create",
            "when":{"fact":"content.link_count","op":"gte","value":5},
            "then":{"score":60,"reason":"SPAM"}
        }));
        let c = compile(&r).unwrap();
        let empty = Facts::new("post.create");
        assert!(!c.satisfies_requires(&empty));
    }
}
