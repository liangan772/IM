//! 风控服务的进程内部分。
//!
//! # 热更新为什么用 `ArcSwap`
//!
//! 规则集每次发布都要在**不中断请求**的前提下换掉。用 `RwLock<RuleSet>` 的话，
//! 写侧拿写锁期间所有读侧会排队——而风控在每条写请求上都会跑。`ArcSwap`
//! 的写是「构造一份新的、原子换指针」，读侧永远只是原子读 + 引用计数 clone，
//! 没有锁、没有等待，也不会读到「一半旧一半新」的中间态。
//!
//! # 失败策略
//!
//! 规则集加载失败时**保留旧快照**继续服务，而不是清空。清空等于把风控
//! 关掉，这是最坏的结果。启动时如果一条规则都没加载到（比如表是空的），
//! 会打 warn 并标记 `degraded`，让监控能看见「风控此时没有生效」。

use std::sync::atomic::{AtomicI64, Ordering};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use serde_json::Value as Json;

use im_core::risk::{Decision, Facts, Outcome, RuleSet, Value};
use im_db::Db;
use im_shared::Result;

pub struct RiskEngine {
    snap: ArcSwap<RuleSet>,
    /// PG 里 `risk_rulesets.version`，落判决时带上，回放才能复现。
    version: AtomicI64,
    enabled: bool,
}

impl RiskEngine {
    /// 启动时加载。**加载失败不 panic**：宁可让服务带旧快照（此处为空）起来，
    /// 也不能因为规则表读不到就整个服务不可用——风控是增强，不是单点。
    pub async fn load(db: &Db, enabled: bool) -> Result<Self> {
        let (ruleset, version) = match load_snapshot(db).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "规则集加载失败，风控将以空规则集启动");
                (RuleSet::empty("fallback"), 0)
            }
        };

        if ruleset.is_empty() {
            tracing::warn!("风控规则集为空：所有动作都会得到 Allow");
        }
        for p in ruleset.validate() {
            tracing::warn!(problem = %p, "规则集自检发现问题");
        }

        Ok(Self {
            snap: ArcSwap::from_pointee(ruleset),
            version: AtomicI64::new(version),
            enabled,
        })
    }

    /// 发布新快照。调用方负责先编译成功再调这里——编译失败的规则集不允许上线。
    pub fn swap(&self, ruleset: RuleSet, version: i64) {
        self.snap.store(std::sync::Arc::new(ruleset));
        self.version.store(version, Ordering::Release);
    }

    pub fn snapshot(&self) -> arc_swap::Guard<std::sync::Arc<RuleSet>> {
        self.snap.load()
    }

    pub fn version(&self) -> i64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn is_degraded(&self) -> bool {
        !self.enabled || self.snap.load().is_empty()
    }

    /// 求值。`subject` 是稳定的主体标识（用户 ID），灰度分桶要用它。
    ///
    /// 风控关闭时返回 `Allow`，**但仍然返回结构完整的 `Outcome`**，
    /// 调用方不需要写 `if enabled` 分支。
    pub fn evaluate(&self, facts: &Facts, subject: &str) -> Outcome {
        let snap = self.snap.load();
        if !self.enabled {
            return Outcome {
                decision: Decision::Allow,
                score: 0,
                hits: Vec::new(),
                skipped_missing: Vec::new(),
                ruleset_version: snap.version().to_string(),
            };
        }
        snap.evaluate_for(facts, subject)
    }
}

async fn load_snapshot(db: &Db) -> Result<(RuleSet, i64)> {
    let rules = im_db::repo::risk::load_rules(db.pool()).await?;
    let thresholds = im_db::repo::risk::load_thresholds(db.pool()).await?;
    let version = im_db::repo::risk::latest_version(db.pool()).await?;

    let rs = RuleSet::build(format!("v{version}"), &rules, thresholds)
        .map_err(|e| im_shared::Error::Internal(format!("规则集编译失败：{e}")))?;
    Ok((rs, version))
}

/// 重新从库里拉取并编译。运营发布后用。
pub async fn reload(db: &Db, engine: &RiskEngine) -> Result<i64> {
    let (rs, version) = load_snapshot(db).await?;
    engine.swap(rs, version);
    Ok(version)
}

/// 事实收集器。把散落在各处的输入整理成 `Facts`。
///
/// 这里的每个字段都对应 `FactSchema` 里声明过的一个名字。**取不到的字段
/// 就不设**，让规则自己在 `requires` 上跳过——绝不填 0 兜底。
pub struct FactBuilder {
    facts: Facts,
}

/// 已从 Redis 读到的速率值。`None` 表示这一项读失败或没启用，
/// 对应规则整条跳过。
#[derive(Default, Debug, Clone)]
pub struct Rates {
    pub msg_1m: Option<i64>,
    pub msg_10s: Option<i64>,
    pub post_1m: Option<i64>,
    pub comment_10m: Option<i64>,
    pub guild_join_1h: Option<i64>,
}

impl FactBuilder {
    pub fn new(action: &str) -> Self {
        Self {
            facts: Facts::new(action),
        }
    }

    pub fn account(&mut self, created_at: DateTime<Utc>, now: DateTime<Utc>) -> &mut Self {
        let hours = (now - created_at).num_minutes() as f64 / 60.0;
        self.set("user.account_age_hours", Value::Float(hours.max(0.0)));
        self
    }

    pub fn violation_count(&mut self, n: i64) -> &mut Self {
        self.set("user.violation_count", Value::Int(n));
        self
    }

    pub fn content(&mut self, text: &str) -> &mut Self {
        self.set("content.len", Value::Int(text.chars().count() as i64));
        self.set("content.link_count", Value::Int(count_links(text)));
        self
    }

    /// 速率类事实。只有拿到了才设，拿不到就留着缺失。
    pub fn rates(&mut self, r: &Rates) -> &mut Self {
        if let Some(v) = r.msg_1m {
            self.set("rate.msg_1m", Value::Int(v));
        }
        if let Some(v) = r.msg_10s {
            self.set("rate.msg_10s", Value::Int(v));
        }
        if let Some(v) = r.post_1m {
            self.set("rate.post_1m", Value::Int(v));
        }
        if let Some(v) = r.comment_10m {
            self.set("rate.comment_10m", Value::Int(v));
        }
        if let Some(v) = r.guild_join_1h {
            self.set("rate.guild_join_1h", Value::Int(v));
        }
        self
    }

    pub fn guild(&mut self, age_days: f64, member_count: i64) -> &mut Self {
        self.set("guild.age_days", Value::Float(age_days.max(0.0)));
        self.set("guild.member_count", Value::Int(member_count));
        self
    }

    pub fn cert_kind(&mut self, kind: &str) -> &mut Self {
        self.set("cert.kind", Value::Str(kind.to_string()));
        self
    }

    pub fn set(&mut self, name: &str, v: Value) -> &mut Self {
        if !self.facts.set(name, v) {
            // 字段名写错是埋点 bug，必须吼出来，否则规则会永远静默不命中
            tracing::error!(field = name, "事实字段不在 schema 中，该值被丢弃");
        }
        self
    }

    pub fn set_json(&mut self, name: &str, v: &Json) -> &mut Self {
        if !self.facts.set_json(name, v) {
            tracing::error!(field = name, "事实字段不在 schema 中，该值被丢弃");
        }
        self
    }

    pub fn build(self) -> Facts {
        self.facts
    }
}

/// 链接计数。刻意做得笨且快：只认 `http(s)://` 与 `www.`，不做完整 URL 解析。
/// 风控要的是「这条内容里塞了多少个外链」这个量级判断，不是精确解析结果。
pub fn count_links(text: &str) -> i64 {
    let lower = text.to_ascii_lowercase();
    let mut n = 0i64;
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find("http") {
        let at = idx + pos;
        let rest = &lower[at..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            n += 1;
            idx = at + 8;
        } else {
            idx = at + 4;
        }
        if idx >= lower.len() {
            break;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_counting_handles_common_shapes() {
        assert_eq!(count_links("no links here"), 0);
        assert_eq!(count_links("see https://a.com and http://b.cn"), 2);
        assert_eq!(count_links("HTTPS://UPPER.COM"), 1);
        assert_eq!(count_links("httpx://not-a-link"), 0);
    }

    #[test]
    fn facts_skip_missing_rates_instead_of_zeroing() {
        let mut b = FactBuilder::new("post.create");
        b.content("hello").rates(&Rates::default());
        let f = b.build();
        // 没拿到速率就不设：规则会整条跳过，而不是看到 0 认为「没超限」
        assert!(!f.has(im_core::risk::FactSchema::id_of("rate.post_1m").unwrap()));
        assert!(f.has(im_core::risk::FactSchema::id_of("content.len").unwrap()));
    }

    #[test]
    fn account_age_is_expressed_in_hours() {
        let now = Utc::now();
        let mut b = FactBuilder::new("post.create");
        b.account(now - chrono::Duration::minutes(90), now);
        let f = b.build();
        let v = f
            .get(im_core::risk::FactSchema::id_of("user.account_age_hours").unwrap())
            .unwrap();
        assert_eq!(v.as_f64().unwrap(), 1.5);
    }
}
