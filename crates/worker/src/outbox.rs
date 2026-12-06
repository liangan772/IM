//! Outbox 投递循环。
//!
//! # 这个循环的三个不变量
//!
//! 1. **认领与标记在同一个事务里**。`FOR UPDATE SKIP LOCKED` 的锁只在事务
//!    内有效，跨事务就会出现「两个 worker 抢同一批」或者「投递成功但标记
//!    失败导致重复投递」。
//! 2. **投递失败不能回滚整个事务**。一条消息投不出去不该拖累同批的其它
//!    消息；只对它自己 `attempts += 1`，下轮重试。
//! 3. **毒消息必须能出队**。`attempts` 超过阈值的事件会被"隔离"（标记为
//!    已发布但保留原行），否则队头一条坏消息能把整个队列堵死。

use std::time::Duration;

use serde_json::json;

use im_cache::Cache;
use im_db::{repo, Db};

const BATCH: i64 = 100;
const MAX_ATTEMPTS: i32 = 10;
const IDLE_SLEEP: Duration = Duration::from_millis(150);

pub struct OutboxPump {
    db: Db,
    cache: Cache,
    node_id: String,
}

impl OutboxPump {
    pub fn new(db: Db, cache: Cache, node_id: impl Into<String>) -> Self {
        Self {
            db,
            cache,
            node_id: node_id.into(),
        }
    }

    pub async fn run(self) {
        let mut broker = match self.cache.broker().await {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(error = %e, "初始化广播失败，outbox 投递任务退出");
                return;
            }
        };

        tracing::info!(node = %self.node_id, "outbox 投递任务已启动");

        loop {
            match self.tick(&mut broker).await {
                Ok(0) => {
                    tokio::time::sleep(IDLE_SLEEP).await;
                }
                Ok(n) => {
                    tracing::debug!(published = n, "投递完成一批");
                }
                Err(e) => {
                    // 数据库或缓存抖动：退避 1 秒再试，绝不退出循环。
                    // 这个任务退出等于整条投递链路静默停止。
                    tracing::error!(error = %e, "本轮投递失败，1 秒后重试");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn tick(&self, broker: &mut im_cache::Broker) -> anyhow::Result<usize> {
        let mut tx = self.db.pool().begin().await?;
        let batch = repo::outbox::claim(&mut tx, BATCH).await?;

        if batch.is_empty() {
            tx.rollback().await.ok();
            return Ok(0);
        }

        let mut published = 0usize;
        for row in &batch {
            let topic = fanout_topic(&row.event_type, &row.payload, &row.aggregate_id);
            // 无条件走一遍整理：`fanout_payload` 对不认识的类型原样返回，
            // 所以这里不需要维护一份「哪些类型要处理」的清单——清单迟早
            // 会和 fanout_payload 里的 match 分支不同步，那时新事件类型
            // 就会以原始 outbox 载荷的形态漏到客户端。
            let out = fanout_payload(&row.payload);
            let bytes = serde_json::to_vec(&out).unwrap_or_default();

            match broker.publish(&topic, bytes).await {
                Ok(_) => {
                    repo::outbox::mark_published(&mut tx, row.id).await?;
                    published += 1;
                }
                Err(e) => {
                    let attempts = repo::outbox::bump_attempt(&mut tx, row.id).await?;
                    tracing::warn!(
                        id = row.id,
                        attempts,
                        error = %e,
                        "投递失败，本轮跳过"
                    );
                }
            }
        }

        // 隔离毒消息：attempts 超限的标记为已发布，让队头继续前进
        let quarantined = repo::outbox::quarantine(&mut tx, MAX_ATTEMPTS).await?;
        if quarantined > 0 {
            tracing::error!(count = quarantined, "隔离超限事件（需人工排查）");
        }

        tx.commit().await?;
        Ok(published)
    }
}

/// 事件类型 → 广播主题。
///
/// 消息类事件和已读回执都发到频道主题；其它类型暂不广播（由 outbox 保留，
/// 供后续补偿任务或推送服务消费）。
///
/// 「已读回执也要走频道主题」这句话不显然：已读不是消息，但它只对
/// **同一个频道里的订阅者**有意义。换个主题名就意味着网关要多维护一类
/// 订阅，而多一类订阅就多一处「有人在听、但没人在发」的静默故障。
fn fanout_topic(
    event_type: &str,
    payload: &serde_json::Value,
    aggregate_id: &uuid::Uuid,
) -> String {
    // 控制面指令：所有网关节点都要收到，不能按频道分片
    if event_type == "channel.member.removed" || event_type == "user.banned" {
        return im_cache::keys::control().to_string();
    }
    if event_type.starts_with("message.") || event_type == "channel.read" {
        if let Some(cid) = payload.get("channel_id").and_then(|v| v.as_str()) {
            if let Ok(id) = uuid::Uuid::parse_str(cid) {
                return im_cache::keys::channel_fanout(&id);
            }
        }
    }
    format!("im:events:{}", aggregate_id)
}

/// 把 outbox 的原始事件整理成下行广播帧。
///
/// 关键点：**按事件类型区分**，而不是全部压成一种。如果编辑和下架都发
/// 成 `message`，客户端根本没法判断该「合并」还是「移除」，只能把每条
/// 广播都当成新消息塞进列表——编辑就会变成消息重复，下架则完全看不出。
///
/// 帧里的载荷自包含：客户端不需要为了渲染再回查一次接口。
pub fn fanout_payload(payload: &serde_json::Value) -> serde_json::Value {
    let kind = payload
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("message.created");

    match kind {
        "message.created" | "message.updated" => json!({
            "type": kind,
            "channel_id": payload.get("channel_id"),
            "seq": payload.get("seq"),
            "message": {
                "id": payload.get("message_id"),
                "seq": payload.get("seq"),
                "sender_id": payload.get("sender_id"),
                "kind": payload.get("kind"),
                "content": payload.get("content"),
                "reply_to": payload.get("reply_to"),
                "created_at": payload.get("created_at"),
                "edited_at": payload.get("edited_at"),
            }
        }),
        "message.deleted" => json!({
            "type": "message.deleted",
            "channel_id": payload.get("channel_id"),
            "seq": payload.get("seq"),
            "message_id": payload.get("message_id"),
        }),
        // 已读回执：只带「谁读到了哪」，不带消息体。
        //
        // 客户端拿到后有两种用法：更新群里的已读人数，或者在多端之间
        // 同步未读数。两者都不需要重新拉消息，所以这里刻意不带内容。
        "channel.read" => json!({
            "type": "channel.read",
            "channel_id": payload.get("channel_id"),
            "user_id": payload.get("user_id"),
            "seq": payload.get("seq"),
        }),
        // 未知类型原样透传：宁可让客户端收到一个它不认识的帧（可以忽略），
        // 也不要在 worker 里把它吞掉。
        _ => payload.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_events_route_to_channel_topic() {
        let cid = uuid::Uuid::now_v7();
        let p = json!({"channel_id": cid.to_string()});
        let t = fanout_topic("message.created", &p, &uuid::Uuid::nil());
        assert_eq!(t, im_cache::keys::channel_fanout(&cid));
    }

    #[test]
    fn delete_frames_carry_seq_but_no_body() {
        let cid = uuid::Uuid::now_v7();
        let out = fanout_payload(&json!({
            "type": "message.deleted",
            "channel_id": cid,
            "seq": 42,
            "message_id": 7,
        }));
        assert_eq!(out["type"], "message.deleted");
        assert_eq!(out["seq"], 42);
        assert!(out.get("message").is_none(), "下架帧不该带消息体");
    }

    #[test]
    fn update_frames_are_distinguishable_from_create() {
        let out = fanout_payload(&json!({
            "type": "message.updated",
            "channel_id": uuid::Uuid::now_v7(),
            "seq": 1,
            "content": {"text": "改过的"},
            "edited_at": 1_700_000_000_000i64,
        }));
        assert_eq!(out["type"], "message.updated");
        assert_eq!(out["message"]["content"]["text"], "改过的");
    }

    #[test]
    fn unknown_events_fall_back_to_aggregate_topic() {
        let aid = uuid::Uuid::now_v7();
        let t = fanout_topic("guild.created", &json!({}), &aid);
        assert!(t.starts_with("im:events:"));
        assert!(t.contains(&aid.to_string()));
    }

    #[test]
    fn read_receipts_share_the_channel_topic() {
        let cid = uuid::Uuid::now_v7();
        let p = json!({"channel_id": cid.to_string()});
        let t = fanout_topic("channel.read", &p, &uuid::Uuid::nil());
        assert_eq!(
            t,
            im_cache::keys::channel_fanout(&cid),
            "已读回执必须和消息走同一个主题，否则网关要维护第二套订阅"
        );
    }

    #[test]
    fn read_receipt_frames_carry_no_message_body() {
        let out = fanout_payload(&json!({
            "type": "channel.read",
            "channel_id": uuid::Uuid::now_v7(),
            "user_id": uuid::Uuid::now_v7(),
            "seq": 88,
        }));
        assert_eq!(out["type"], "channel.read");
        assert_eq!(out["seq"], 88);
        assert!(out.get("message").is_none());
    }

    #[test]
    fn non_message_events_pass_through_unchanged() {
        // fanout_payload 现在被无条件调用，必须证明它不会改写未知事件
        let p = json!({"type": "guild.created", "guild_id": "abc"});
        assert_eq!(fanout_payload(&p), p);
    }

    #[test]
    fn member_removal_goes_to_the_control_channel() {
        let cid = uuid::Uuid::now_v7();
        let uid = uuid::Uuid::now_v7();
        let p = json!({
            "type": "channel.member.removed",
            "channel_id": cid.to_string(),
            "user_id": uid.to_string(),
        });
        let t = fanout_topic("channel.member.removed", &p, &cid);
        assert_eq!(t, im_cache::keys::control());
        // 关键：不能发到频道扇出——被踢的人往往就是那个频道唯一的本地监听者，
        // 他说不定刚刚才退订，节点上没有订阅任务，消息会静默丢掉。
        assert_ne!(t, im_cache::keys::channel_fanout(&cid));
    }

    #[test]
    fn ban_notice_goes_to_the_control_channel() {
        let uid = uuid::Uuid::now_v7();
        let p = json!({"type": "user.banned", "user_id": uid.to_string(), "status": "banned"});
        assert_eq!(
            fanout_topic("user.banned", &p, &uid),
            im_cache::keys::control()
        );
        // 载荷里已经带 type，fanout_payload 必须原样放行，否则网关收到
        // 一坨没有 type 的 JSON，只能丢弃——封号也就没生效。
        assert_eq!(fanout_payload(&p), p);
    }
}
