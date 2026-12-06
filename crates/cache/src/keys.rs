//! Redis 键名。全部集中在这里，避免散落在业务代码里手拼字符串。
//!
//! 约定：`im:{用途}:{层级}:{标识}`。所有键都能从 PG 重建，
//! 因此**任何键都不允许存只有 Redis 才有的状态**。

use std::fmt::Write as _;

/// 幂等键。`scope` 决定返回什么：`msg` 返回整个消息 JSON。
pub fn idem(scope: &str, key: &str) -> String {
    let mut s = String::with_capacity(32);
    let _ = write!(s, "im:idem:{}:{}", scope, key);
    s
}

/// 固定窗口限流计数。
pub fn rate(bucket: &str, subject: &str, window: &str) -> String {
    format!("im:rl:{bucket}:{window}:{subject}")
}

/// 用户在线租约。value 是节点 ID，TTL 到期即视为离线。
pub fn presence(user_id: &uuid::Uuid) -> String {
    format!("im:presence:{user_id}")
}

/// 频道热消息 ZSET（score 用于排序，member 是 message id）。
pub fn hot(channel_id: &uuid::Uuid) -> String {
    format!("im:hot:{channel_id}")
}

/// 频道广播扇出通道。
pub fn channel_fanout(channel_id: &uuid::Uuid) -> String {
    format!("im:fan:ch:{channel_id}")
}

/// 控制面通道。**每个网关节点都订阅它**，与频道扇出不同：
///
/// 频道扇出是「只订阅本地有接收者的频道」——没人听就不订阅，省资源。
/// 控制面是「所有人都在听」——它的消息是「把某人从某频道踢出去」，
/// 而需要被踢的那个节点，恰恰可能已经没有别的理由去订阅那个频道。
///
/// 只有一个通道名，不做分片：控制事件的频率等于「踢人 / 退群」的次数，
/// 和消息量完全不是一个数量级。
pub fn control() -> &'static str {
    "im:control"
}

/// 用户定向推送通道（多端同步、已读游标）。
pub fn user_fanout(user_id: &uuid::Uuid) -> String {
    format!("im:fan:u:{user_id}")
}

/// WS 一次性握手票据。签发后 30 秒内必须使用，用完立即删除。
pub fn ws_ticket(token: &str) -> String {
    format!("im:wsticket:{token}")
}

/// 证书验真结果短缓存，避免同一个编号被反复打 DB。
pub fn cert_verify(code: &str) -> String {
    format!("im:cert:verify:{code}")
}

/// 规则集快照版本号（发布用，读取方用它判断是否需要 reload）。
pub fn ruleset_version() -> &'static str {
    "im:risk:ruleset:version"
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn keys_are_namespaced_and_deterministic() {
        let id = Uuid::nil();
        assert_eq!(presence(&id), format!("im:presence:{id}"));
        assert_eq!(hot(&id), format!("im:hot:{id}"));
        assert!(channel_fanout(&id).starts_with("im:fan:ch:"));
    }

    #[test]
    fn rate_key_separates_subjects() {
        assert_ne!(rate("post", "u1", "1m"), rate("post", "u2", "1m"));
        assert_ne!(rate("post", "u1", "1m"), rate("post", "u1", "10m"));
    }

    #[test]
    fn idem_scope_is_part_of_the_key() {
        assert_ne!(idem("msg", "abc"), idem("post", "abc"));
    }

    #[test]
    fn control_channel_is_singleton() {
        // 控制面不能随参数变化：所有节点必须订阅同一个名字，否则
        // 「踢人」只会在发布者自己那个节点上生效。
        assert_eq!(control(), control());
        assert!(!control().contains(':') || control().starts_with("im:"));
    }
}
