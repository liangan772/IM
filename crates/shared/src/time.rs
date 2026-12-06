use chrono::{DateTime, Utc};

#[inline]
pub fn now() -> DateTime<Utc> {
    Utc::now()
}

/// 毫秒时间戳。API 出口统一用这个，避免前端解析 RFC3339 的时区歧义。
#[inline]
pub fn millis(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millis_matches_timestamp() {
        let t = DateTime::from_timestamp(1_700_000_000, 123_000_000).unwrap();
        assert_eq!(millis(t), 1_700_000_000_123);
    }
}
