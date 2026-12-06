//! 风控规则的持久化与规则集发布。
//!
//! `risk_rules.expr` 只存 `when` 那一棵 AST；`then`（分数与原因）、`scope`、
//! `priority` 等是独立列。这样运营改分数不需要动 AST，改条件也不影响分数。
//! 组装成 `im_core::risk::Rule` 的过程放在这里，**核心层不依赖任何表结构**。

use serde_json::Value as Json;
use sqlx::PgPool;
use uuid::Uuid;

use im_core::risk::{Consequence, Expr, Rule, Thresholds};
use im_shared::{Error, Result};

use crate::models::RiskRuleRow;

/// 读全部启用规则并组装成 core 能编译的形状。
///
/// 任何一条规则的 `expr` 解析失败都返回错误，而不是跳过它——跳过等于
/// 悄悄降低风控强度，比直接报错危险得多。
pub async fn load_rules(pool: &PgPool) -> Result<Vec<Rule>> {
    // 每条规则可能有多个版本（每次改都新增一行）。这里只取最新版本，
    // 否则同一个 key 会出现两条，规则集里就重复求值、分数翻倍。
    // DISTINCT ON 要求 ORDER BY 以去重列开头，所以优先级排序放到 Rust 侧做。
    let rows = sqlx::query_as::<_, RiskRuleRow>(
        r#"
        SELECT DISTINCT ON (scope, key)
               key, scope, priority, expr, score, reason, hard_deny, stop, canary_pct, requires
        FROM risk_rules
        WHERE enabled = true
        ORDER BY scope, key, version DESC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let when: Expr = serde_json::from_value(r.expr)
            .map_err(|e| Error::Internal(format!("规则 {} 的 expr 无法解析：{e}", r.key)))?;
        out.push(Rule {
            id: r.key,
            scope: r.scope,
            priority: r.priority.clamp(0, i32::MAX) as u32,
            when,
            then: Consequence {
                score: r.score,
                reason: r.reason,
            },
            requires: r.requires,
            stop: r.stop,
            hard_deny: r.hard_deny,
            canary_pct: r.canary_pct,
            note: String::new(),
        });
    }
    out.sort_by_key(|r: &Rule| r.priority);
    Ok(out)
}

/// 读当前生效的阈值。存在最近一次发布的规则集里，不单独建表。
pub async fn load_thresholds(pool: &PgPool) -> Result<Thresholds> {
    let r: Option<(Json,)> =
        sqlx::query_as("SELECT thresholds FROM risk_rulesets ORDER BY version DESC LIMIT 1")
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;

    match r {
        None => Ok(Thresholds::default()),
        Some((v,)) => serde_json::from_value(v)
            .map_err(|e| Error::Internal(format!("规则集阈值无法解析：{e}"))),
    }
}

/// 发布一份新规则集。返回自增的版本号——落 `risk_decisions` 时用它标记
/// 「这次判决用的是哪一版规则」，回放才有意义。
pub async fn publish_ruleset(
    pool: &PgPool,
    rule_keys: &[String],
    thresholds: &Thresholds,
    published_by: Option<Uuid>,
    note: &str,
) -> Result<i64> {
    thresholds
        .validate()
        .map_err(|e| Error::invalid(format!("阈值非法：{e}")))?;

    let th = serde_json::to_value(thresholds)
        .map_err(|e| Error::Internal(format!("阈值序列化失败：{e}")))?;

    let r: (i64,) = sqlx::query_as(
        r#"
        INSERT INTO risk_rulesets (rule_keys, thresholds, published_by, note)
        VALUES ($1, $2, $3, $4)
        RETURNING version
        "#,
    )
    .bind(rule_keys)
    .bind(th)
    .bind(published_by)
    .bind(note)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;

    Ok(r.0)
}

pub async fn latest_version(pool: &PgPool) -> Result<i64> {
    let r: Option<(i64,)> =
        sqlx::query_as("SELECT version FROM risk_rulesets ORDER BY version DESC LIMIT 1")
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;
    Ok(r.map(|x| x.0).unwrap_or(0))
}

/// 新建/更新一条规则。运营后台的唯一写入口。
pub struct UpsertRule<'a> {
    pub scope: &'a str,
    pub key: &'a str,
    pub priority: i32,
    pub expr: Json,
    pub score: i32,
    pub reason: &'a str,
    pub hard_deny: bool,
    pub stop: bool,
    pub canary_pct: i32,
    pub requires: &'a [String],
    pub note: &'a str,
    pub updated_by: Option<Uuid>,
}

/// 写规则。每次变更都自增 `version`，不覆盖历史——风控最怕「改了规则
/// 却不知道改前是什么样」，回放时需要的正是旧版本。
pub async fn upsert_rule(pool: &PgPool, r: UpsertRule<'_>) -> Result<i32> {
    if r.canary_pct < -1 || r.canary_pct > 100 {
        return Err(Error::invalid("canary_pct 必须是 -1 或 0..=100"));
    }
    if !(0..=200).contains(&r.score) {
        return Err(Error::invalid("score 必须在 0..=200"));
    }

    let next: (i32,) = sqlx::query_as(
        r#"
        SELECT COALESCE(MAX(version), 0) + 1 FROM risk_rules WHERE scope = $1 AND key = $2
        "#,
    )
    .bind(r.scope)
    .bind(r.key)
    .fetch_one(pool)
    .await
    .map_err(Error::Db)?;

    sqlx::query(
        r#"
        INSERT INTO risk_rules
            (id, scope, key, priority, version, expr, score, reason, hard_deny, stop,
             canary_pct, requires, note, updated_by)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
        "#,
    )
    .bind(im_shared::id::new_id())
    .bind(r.scope)
    .bind(r.key)
    .bind(r.priority)
    .bind(next.0)
    .bind(r.expr)
    .bind(r.score)
    .bind(r.reason)
    .bind(r.hard_deny)
    .bind(r.stop)
    .bind(r.canary_pct)
    .bind(r.requires)
    .bind(r.note)
    .bind(r.updated_by)
    .execute(pool)
    .await
    .map_err(Error::Db)?;

    Ok(next.0)
}

/// 只取每个 `(scope, key)` 的最新版本，即「当前规则」。
pub async fn current_rules(pool: &PgPool) -> Result<Vec<RiskRuleRow>> {
    sqlx::query_as::<_, RiskRuleRow>(
        r#"
        SELECT DISTINCT ON (scope, key)
               key, scope, priority, expr, score, reason, hard_deny, stop, canary_pct, requires
        FROM risk_rules
        WHERE enabled = true
        ORDER BY scope, key, version DESC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 近 N 条拦截判决，审核队列的输入。
pub async fn recent_blocked(
    pool: &PgPool,
    limit: i64,
) -> Result<Vec<crate::models::RiskDecisionRow>> {
    sqlx::query_as::<_, crate::models::RiskDecisionRow>(
        r#"
        SELECT id, trace_id, subject_type, subject_id, action, facts, hits,
               score, decision, ruleset_version, latency_us, created_at
        FROM risk_decisions
        WHERE decision IN ('Deny','Review')
        ORDER BY id DESC
        LIMIT $1
        "#,
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}
