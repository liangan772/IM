//! 校验种子迁移里的规则**真的能编译**。
//!
//! 这样做而不是在 Rust 里抄一份规则常量：抄一份之后，迁移和测试会各自
//! 漂移，测试永远是绿的，线上却加载失败。这里直接从 SQL 文件里把
//! `'{...}'::jsonb` 的字面量抠出来编译，改迁移就等于改测试。
//!
//! 覆盖的两类错误：
//! 1. `expr` 用了 `FactSchema` 里没有的字段名 → `UnknownField`；
//! 2. `requires` 声明了不存在的字段 → 同样在编译期拒绝。

use std::collections::BTreeSet;

use im_core::risk::{compile, Consequence, Expr, FactSchema, Rule, RuleSet, Thresholds};

const SEED: &str = include_str!("../../../migrations/0003_seed_risk.sql");

/// 抠出所有 `'{...}'::jsonb` 里的 JSON 文本。
fn jsonb_literals(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\'' && bytes[i + 1] == b'{' {
            let start = i + 1;
            if let Some(rel) = sql[start..].find("}'::jsonb") {
                out.push(sql[start..start + rel + 1].to_string());
                i = start + rel + 6;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// 抠出所有 `ARRAY['a','b']` 里的字段名。
fn array_literals(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = sql;
    while let Some(p) = rest.find("ARRAY[") {
        let after = &rest[p + 6..];
        let Some(end) = after.find(']') else { break };
        out.push(after[..end].to_string());
        rest = &after[end..];
    }
    out
}

#[test]
fn seed_migration_is_parseable() {
    let exprs = jsonb_literals(SEED);
    assert!(
        exprs.len() >= 5,
        "从迁移里只抠到 {} 个 jsonb 字面量，解析逻辑可能失效了",
        exprs.len()
    );
}

#[test]
fn every_seed_expr_compiles() {
    let mut checked = 0;

    for raw in jsonb_literals(SEED) {
        // 跳过阈值之类的非规则 JSON
        if !raw.contains("\"op\"") {
            continue;
        }
        let expr: Expr = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("种子规则表达式无法解析：{e}\n原文：{raw}"));

        let rule = Rule {
            id: format!("seed.{checked}"),
            scope: "*".into(),
            priority: 100,
            when: expr,
            then: Consequence {
                score: 10,
                reason: "SEED".into(),
            },
            requires: Vec::new(),
            stop: false,
            hard_deny: false,
            canary_pct: 0,
            note: String::new(),
        };
        if let Err(e) = compile(&rule) {
            panic!("种子规则编译失败：{e}\n原文：{raw}");
        }
        checked += 1;
    }

    assert!(checked >= 5, "只校验了 {checked} 条规则，抠取逻辑可能失效");
}

#[test]
fn every_requires_field_exists_in_schema() {
    const PREFIXES: [&str; 9] = [
        "req.", "user.", "rate.", "content.", "guild.", "rep.", "ip.", "device.", "cert.",
    ];
    let known: BTreeSet<&str> = FactSchema::NAMES.iter().copied().collect();
    let mut checked = 0;

    for arr in array_literals(SEED) {
        for item in arr.split(',') {
            let name = item.trim().trim_matches('\'');
            // 只校验长得像事实字段的项。规则 key（msg.flood.1m）不在这套前缀里。
            if !PREFIXES.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            assert!(
                known.contains(name),
                "种子迁移声明了不存在的事实字段：{name}"
            );
            checked += 1;
        }
    }

    assert!(
        checked >= 5,
        "只校验了 {checked} 个字段引用，抠取逻辑可能失效"
    );
}

#[test]
fn seed_thresholds_are_monotonic() {
    let th = Thresholds {
        observe: 20,
        challenge: 45,
        review: 70,
        deny: 90,
    };
    assert_eq!(Thresholds::default().observe, th.observe);
    assert!(th.validate().is_ok());

    // 迁移里的阈值必须和默认值一致，否则文档与实现会说两套话
    let raw = jsonb_literals(SEED)
        .into_iter()
        .find(|s| s.contains("\"observe\""))
        .expect("迁移里应有阈值字面量");
    let parsed: Thresholds = serde_json::from_str(&raw).expect("阈值 JSON 不合法");
    assert_eq!(parsed.observe, th.observe);
    assert_eq!(parsed.deny, th.deny);
}

#[test]
fn full_seed_ruleset_builds() {
    let mut rules = Vec::new();
    for (i, raw) in jsonb_literals(SEED).into_iter().enumerate() {
        if !raw.contains("\"op\"") {
            continue;
        }
        let expr: Expr = serde_json::from_str(&raw).unwrap();
        rules.push(Rule {
            id: format!("seed.{i}"),
            scope: "message.create".into(),
            priority: i as u32,
            when: expr,
            then: Consequence {
                score: 30,
                reason: "SEED".into(),
            },
            requires: Vec::new(),
            stop: false,
            hard_deny: false,
            canary_pct: 0,
            note: String::new(),
        });
    }

    let rs =
        RuleSet::build("seed", &rules, Thresholds::default()).expect("整份种子规则集应当可以构建");
    assert!(rs.validate().is_empty(), "规则集自检不应有问题");
    assert!(!rs.is_empty());
}
