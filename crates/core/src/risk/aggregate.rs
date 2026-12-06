//! 裁决聚合。纯函数：同一批命中 + 同一组阈值，任何时候都得到同一结果。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Observe,
    Challenge,
    Review,
    Deny,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::Observe => "observe",
            Decision::Challenge => "challenge",
            Decision::Review => "review",
            Decision::Deny => "deny",
        }
    }

    pub fn is_blocking(self) -> bool {
        matches!(self, Decision::Deny)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Thresholds {
    pub observe: i32,
    pub challenge: i32,
    pub review: i32,
    pub deny: i32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            observe: 20,
            challenge: 45,
            review: 70,
            deny: 90,
        }
    }
}

impl Thresholds {
    /// 阈值必须严格递增，否则区间有歧义。加载规则集时校验。
    pub fn validate(&self) -> Result<(), String> {
        let seq = [self.observe, self.challenge, self.review, self.deny];
        if seq.windows(2).any(|w| w[0] >= w[1]) {
            return Err(format!("阈值必须严格递增，当前：{seq:?}"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuleHit {
    pub key: String,
    pub score: i32,
    pub reason: String,
    pub hard_deny: bool,
    pub stop: bool,
    /// 影子模式命中的规则：记录但不计分、不影响裁决。
    pub shadow: bool,
}

pub const SCORE_MIN: i32 = -20;
pub const SCORE_MAX: i32 = 200;

/// 分数落区间 → 裁决。硬拒绝优先于分数。
pub fn aggregate(hits: &[RuleHit], th: &Thresholds) -> (Decision, i32) {
    if hits.iter().any(|h| h.hard_deny && !h.shadow) {
        let score: i32 = hits
            .iter()
            .filter(|h| !h.shadow)
            .map(|h| h.score)
            .sum::<i32>()
            .clamp(SCORE_MIN, SCORE_MAX);
        return (Decision::Deny, score);
    }

    let score: i32 = hits
        .iter()
        .filter(|h| !h.shadow)
        .map(|h| h.score)
        .sum::<i32>()
        .clamp(SCORE_MIN, SCORE_MAX);

    let decision = if score >= th.deny {
        Decision::Deny
    } else if score >= th.review {
        Decision::Review
    } else if score >= th.challenge {
        Decision::Challenge
    } else if score >= th.observe {
        Decision::Observe
    } else {
        Decision::Allow
    };

    (decision, score)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(score: i32) -> RuleHit {
        RuleHit {
            key: "r".into(),
            score,
            reason: "R".into(),
            hard_deny: false,
            stop: false,
            shadow: false,
        }
    }

    #[test]
    fn thresholds_map_to_five_bands() {
        let th = Thresholds::default();
        assert_eq!(aggregate(&[], &th).0, Decision::Allow);
        assert_eq!(aggregate(&[hit(20)], &th).0, Decision::Observe);
        assert_eq!(aggregate(&[hit(45)], &th).0, Decision::Challenge);
        assert_eq!(aggregate(&[hit(70)], &th).0, Decision::Review);
        assert_eq!(aggregate(&[hit(90)], &th).0, Decision::Deny);
    }

    #[test]
    fn score_is_clamped_both_ends() {
        let th = Thresholds::default();
        assert_eq!(aggregate(&[hit(500)], &th).1, SCORE_MAX);
        assert_eq!(aggregate(&[hit(-500)], &th).1, SCORE_MIN);
    }

    #[test]
    fn whitelist_negative_scores_can_offset() {
        let th = Thresholds::default();
        let (d, s) = aggregate(&[hit(60), hit(-25)], &th);
        assert_eq!(s, 35);
        assert_eq!(d, Decision::Observe);
    }

    #[test]
    fn hard_deny_ignores_score() {
        let th = Thresholds::default();
        let mut h = hit(0);
        h.hard_deny = true;
        let (d, _) = aggregate(&[h], &th);
        assert_eq!(d, Decision::Deny, "硬拒绝不看分数");
    }

    #[test]
    fn shadow_hits_never_change_the_verdict() {
        let th = Thresholds::default();
        let mut shadow = hit(100);
        shadow.shadow = true;
        assert_eq!(aggregate(&[shadow], &th).0, Decision::Allow);

        let mut shadow_deny = hit(0);
        shadow_deny.hard_deny = true;
        shadow_deny.shadow = true;
        assert_eq!(aggregate(&[shadow_deny], &th).0, Decision::Allow);
    }

    #[test]
    fn invalid_thresholds_are_rejected() {
        let bad = Thresholds {
            observe: 50,
            challenge: 40,
            review: 70,
            deny: 90,
        };
        assert!(bad.validate().is_err());
        assert!(Thresholds::default().validate().is_ok());
    }
}
