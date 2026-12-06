//! 求值：把编译好的指令流跑成布尔值。
//!
//! 用栈式虚拟机而不是递归求值，原因有三：
//! 1. 线性遍历，缓存友好，深树不爆栈；
//! 2. 指令流可序列化存库，全机复用，启动不必重新编译 AST；
//! 3. 可以静态统计「实际读取了哪些字段」，与 `requires` 交叉校验。

use super::ast::Op;
use super::compile::Instr;
use super::facts::{Facts, Value};

/// 执行指令流。返回 `None` 表示运行时异常（栈下溢、类型不匹配），
/// 调用方应视为「本条规则不命中」并记 `RULE_INVALID`，而不是当作 true。
pub fn run(instrs: &[Instr], facts: &Facts) -> Option<bool> {
    let mut stack: Vec<Value> = Vec::with_capacity(8);
    let mut ip: usize = 0;

    while ip < instrs.len() {
        match &instrs[ip] {
            Instr::Load(id) => {
                // 缺字段在引擎入口已经拦掉（requires），这里仍要防御：
                // 缺字段的规则求值结果必须是 false，不能是「空字符串等于空串」。
                {
                    let v = facts.get(*id)?;
                    stack.push(v.clone())
                }
                ip += 1;
            }
            Instr::Const(v) => {
                stack.push(v.clone());
                ip += 1;
            }
            Instr::Cmp(op) => {
                let rhs = stack.pop()?;
                let lhs = stack.pop()?;
                stack.push(Value::Bool(compare(&lhs, &rhs, *op)?));
                ip += 1;
            }
            Instr::In(set) => {
                let v = stack.pop()?;
                let s = v.as_str()?;
                stack.push(Value::Bool(set.iter().any(|x| x == s)));
                ip += 1;
            }
            Instr::Contains => {
                let needle = stack.pop()?;
                let hay = stack.pop()?;
                let n = needle.as_str()?;
                let h = hay.as_str()?;
                stack.push(Value::Bool(h.contains(n)));
                ip += 1;
            }
            Instr::Prefix => {
                let needle = stack.pop()?;
                let hay = stack.pop()?;
                let n = needle.as_str()?;
                let h = hay.as_str()?;
                stack.push(Value::Bool(h.starts_with(n)));
                ip += 1;
            }
            Instr::Not => {
                let v = stack.pop()?;
                stack.push(Value::Bool(!v.as_bool()?));
                ip += 1;
            }
            Instr::JumpIfFalse(off) => {
                let v = stack.pop()?;
                if !v.as_bool()? {
                    ip = ip.wrapping_add(*off as usize);
                } else {
                    ip += 1;
                }
            }
            Instr::JumpIfTrue(off) => {
                let v = stack.pop()?;
                if v.as_bool()? {
                    ip = ip.wrapping_add(*off as usize);
                } else {
                    ip += 1;
                }
            }
            Instr::Jump(off) => {
                ip = ip.wrapping_add(*off as usize);
            }
        }
    }

    // 正常编译产物必然恰好留下一个布尔值
    match stack.pop() {
        Some(Value::Bool(b)) if stack.is_empty() => Some(b),
        _ => None,
    }
}

fn compare(lhs: &Value, rhs: &Value, op: Op) -> Option<bool> {
    match op {
        Op::Eq | Op::Ne => {
            let eq = values_eq(lhs, rhs);
            Some(if op == Op::Eq { eq } else { !eq })
        }
        Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
            let (a, b) = (lhs.as_f64()?, rhs.as_f64()?);
            Some(match op {
                Op::Gt => a > b,
                Op::Gte => a >= b,
                Op::Lt => a < b,
                Op::Lte => a <= b,
                _ => unreachable!(),
            })
        }
        // In/Contains/Prefix 由独立指令处理，Cmp 不应收到
        Op::In | Op::Contains | Op::Prefix => None,
    }
}

fn values_eq(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::ast::{Consequence, Expr, FactTest, Rule};
    use crate::risk::compile::compile;

    fn rule(when: serde_json::Value) -> Rule {
        serde_json::from_value(serde_json::json!({
            "id": "t", "scope": "post.create",
            "when": when,
            "then": { "score": 10, "reason": "TEST" }
        }))
        .unwrap()
    }

    fn facts() -> Facts {
        let mut f = Facts::new("post.create");
        f.set("content.link_count", Value::Int(6));
        f.set("user.account_age_hours", Value::Int(3));
        f.set("user.verified_kind", Value::Str(String::new()));
        f
    }

    #[test]
    fn all_of_three_conditions() {
        let r = rule(serde_json::json!({"all": [
            {"fact":"content.link_count","op":"gte","value":5},
            {"fact":"user.account_age_hours","op":"lt","value":24},
            {"fact":"user.verified_kind","op":"eq","value":""}
        ]}));
        let c = compile(&r).unwrap();
        assert_eq!(run(&c.instrs, &facts()), Some(true));
    }

    #[test]
    fn all_is_false_when_one_branch_fails() {
        let r = rule(serde_json::json!({"all": [
            {"fact":"content.link_count","op":"gte","value":50},
            {"fact":"user.account_age_hours","op":"lt","value":24}
        ]}));
        let c = compile(&r).unwrap();
        assert_eq!(run(&c.instrs, &facts()), Some(false));
    }

    #[test]
    fn any_and_not_compose() {
        let r = rule(serde_json::json!({"any": [
            {"fact":"content.link_count","op":"lt","value":1},
            {"not": {"fact":"user.account_age_hours","op":"gt","value":100}}
        ]}));
        let c = compile(&r).unwrap();
        assert_eq!(run(&c.instrs, &facts()), Some(true));
    }

    #[test]
    fn in_and_contains_and_prefix() {
        let mut f = Facts::new("cert.apply");
        f.set("cert.kind", Value::Str("office".into()));
        f.set("content.terms", Value::Str("加我微信领福利".into()));

        let c = compile(&rule(serde_json::json!(
            {"fact":"cert.kind","op":"in","value":["office","qualification"]}
        )))
        .unwrap();
        assert_eq!(run(&c.instrs, &f), Some(true));

        let c = compile(&rule(serde_json::json!(
            {"fact":"content.terms","op":"contains","value":"微信"}
        )))
        .unwrap();
        assert_eq!(run(&c.instrs, &f), Some(true));

        let c = compile(&rule(serde_json::json!(
            {"fact":"content.terms","op":"prefix","value":"加我"}
        )))
        .unwrap();
        assert_eq!(run(&c.instrs, &f), Some(true));
    }

    #[test]
    fn missing_field_yields_none_not_false_positive() {
        let f = Facts::new("post.create");
        let c = compile(&rule(serde_json::json!(
            {"fact":"content.link_count","op":"gte","value":1}
        )))
        .unwrap();
        assert_eq!(run(&c.instrs, &f), None);
    }

    #[test]
    fn type_mismatch_does_not_panic() {
        let mut f = Facts::new("post.create");
        f.set("content.link_count", Value::Str("很多".into()));
        let c = compile(&rule(serde_json::json!(
            {"fact":"content.link_count","op":"gte","value":1}
        )))
        .unwrap();
        assert_eq!(run(&c.instrs, &f), None);
    }

    #[test]
    fn consequence_is_not_part_of_eval() {
        // 求值只看 when，then 的分数由聚合层处理
        let r = rule(serde_json::json!({"fact":"content.link_count","op":"gte","value":1}));
        assert_eq!(
            r.then,
            Consequence {
                score: 10,
                reason: "TEST".into()
            }
        );
        assert!(matches!(r.when, Expr::Fact(FactTest { .. })));
    }
}
