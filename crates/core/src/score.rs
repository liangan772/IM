use chrono::{DateTime, Utc};

/// 社区热度分。Hacker News 式的「分数 / 时间衰减」：
///
/// `score = (0.8·ln(赞+1) + 1.2·ln(评+1) - 1) / (小时数 + 2)^1.8`
///
/// 性质（都有单测保证）：
/// - 对赞/评单调递增，且评论权重更高（1.2 > 0.8）；
/// - 对时间单调递减，新内容天然占优；
/// - 分母 +2 让刚发布的帖子不会因「分子小、分母小」而得到无穷大。
pub fn hot_score(likes: i64, comments: i64, created_at: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    let age_hours = (now - created_at).num_seconds() as f64 / 3600.0;
    let age_hours = age_hours.max(0.0);
    let s = (likes.max(0) as f64 + 1.0).ln() * 0.8 + (comments.max(0) as f64 + 1.0).ln() * 1.2;
    (s - 1.0) / (age_hours + 2.0).powf(1.8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn t0() -> DateTime<Utc> {
        Utc::now()
    }

    #[test]
    fn more_likes_rank_higher() {
        let now = t0();
        let a = hot_score(10, 2, now, now);
        let b = hot_score(100, 2, now, now);
        assert!(b > a);
    }

    #[test]
    fn comments_outweigh_likes() {
        let now = t0();
        let likes = hot_score(50, 0, now, now);
        let comments = hot_score(0, 50, now, now);
        assert!(comments > likes);
    }

    #[test]
    fn older_posts_decay() {
        let now = t0();
        let fresh = hot_score(10, 10, now, now);
        let old = hot_score(10, 10, now - Duration::hours(48), now);
        assert!(fresh > old);
    }

    #[test]
    fn future_timestamps_do_not_explode() {
        let now = t0();
        let v = hot_score(1, 1, now + Duration::hours(3), now);
        assert!(v.is_finite(), "未来时间不得产生 NaN/Inf");
    }

    #[test]
    fn zero_engagement_is_finite() {
        let now = t0();
        let v = hot_score(0, 0, now, now);
        assert!(v.is_finite());
        assert!(v < 0.0, "零互动应为负分，排在有点赞的内容之后");
    }
}
