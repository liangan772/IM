//! 数据库行模型。
//!
//! 这些结构体是**仓储层的出参**，不是对外 API 的 DTO。区别很重要：
//! 行模型可以带 `password_hash`、`deleted_at`，DTO 绝不能带。转换在
//! `crates/api` 里做，一个字段一个字段显式列出，避免 `#[serde(flatten)]`
//! 把新加的敏感列意外泄露出去。
//!
//! 所有查询都用 `query_as` 运行时绑定，不用 `query!` 宏。原因：`query!`
//! 需要编译期连库，在 CI、离线开发、迁移未执行的机器上都会失败；
//! 代价是列名写错要到运行时才发现，所以每个仓储函数都配了集成测试。

use chrono::{DateTime, Utc};
use serde_json::Value as Json;
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: Uuid,
    pub handle: String,
    pub email: String,
    pub password_hash: String,
    pub display_name: String,
    pub avatar_key: Option<String>,
    pub status: String,
    pub guild_created_count: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct SessionRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub refresh_hash: String,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow)]
pub struct ChannelRow {
    pub id: Uuid,
    pub guild_id: Option<Uuid>,
    pub kind: String,
    pub name: String,
    pub topic: String,
    pub last_seq: i64,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    /// 私有频道：`@everyone` 不打底，只有频道成员 + 显式覆盖生效。
    pub is_private: bool,
}

#[derive(Debug, Clone, FromRow)]
pub struct ChannelMemberRow {
    pub channel_id: Uuid,
    pub user_id: Uuid,
    pub last_read_seq: i64,
    pub muted_until: Option<DateTime<Utc>>,
    pub joined_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct MessageRow {
    pub id: i64,
    pub channel_id: Uuid,
    pub seq: i64,
    pub sender_id: Option<Uuid>,
    pub kind: String,
    pub content: Json,
    pub reply_to: Option<i64>,
    pub client_msg_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub edited_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow)]
pub struct OutboxRow {
    pub id: i64,
    pub aggregate: String,
    pub aggregate_id: Uuid,
    pub event_type: String,
    pub payload: Json,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct GuildRow {
    pub id: Uuid,
    pub slug: String,
    pub name: String,
    pub owner_id: Uuid,
    pub icon_key: Option<String>,
    pub member_count: i32,
    pub max_members: i32,
    pub level: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct GuildMemberRow {
    pub guild_id: Uuid,
    pub user_id: Uuid,
    pub nick: Option<String>,
    pub role_ids: Vec<Uuid>,
    pub joined_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct GuildRoleRow {
    pub id: Uuid,
    pub guild_id: Uuid,
    pub name: String,
    pub color: i32,
    pub permissions: i64,
    pub position: i32,
    pub is_default: bool,
}

#[derive(Debug, Clone, FromRow)]
pub struct OverwriteRow {
    pub channel_id: Uuid,
    pub target_type: String,
    pub target_id: Uuid,
    pub allow: i64,
    pub deny: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct CertificateRow {
    pub id: Uuid,
    pub code: String,
    pub kind: String,
    pub template_id: Option<Uuid>,
    pub guild_id: Option<Uuid>,
    pub holder_user_id: Option<Uuid>,
    pub status: String,
    pub snapshot: Json,
    pub issued_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub signature: String,
    pub key_id: String,
    pub payload_sha256: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct ProjectionRow {
    pub kind: String,
    pub active: bool,
    pub valid_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow)]
pub struct PostRow {
    pub id: Uuid,
    pub community_id: Uuid,
    pub author_id: Option<Uuid>,
    pub title: String,
    pub body_md: String,
    pub status: String,
    pub like_count: i32,
    pub comment_count: i32,
    pub hot_score: f64,
    pub pinned: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct CommentRow {
    pub id: Uuid,
    pub post_id: Uuid,
    pub author_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub path: String,
    pub body_md: String,
    pub like_count: i32,
    pub created_at: DateTime<Utc>,
}

/// 从 `risk_rules` 读出的规则，字段名与 `im_core::risk::Rule` 一一对应，
/// 转换在 `repo::risk::load_rules` 里显式做。
#[derive(Debug, Clone, FromRow)]
pub struct RiskRuleRow {
    pub key: String,
    pub scope: String,
    pub priority: i32,
    pub expr: Json,
    pub score: i32,
    pub reason: String,
    pub hard_deny: bool,
    pub stop: bool,
    pub canary_pct: i32,
    pub requires: Vec<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct RiskDecisionRow {
    pub id: i64,
    pub trace_id: Uuid,
    pub subject_type: String,
    pub subject_id: Option<Uuid>,
    pub action: String,
    pub facts: Json,
    pub hits: Json,
    pub score: i32,
    pub decision: String,
    pub ruleset_version: i64,
    pub latency_us: i32,
    pub created_at: DateTime<Utc>,
}

/// 一次预签发的上传记录。`status` 只在 `confirm` 成功后才是 `ready`——
/// 也就是说，**业务侧引用一个 key 之前应当要求它是 ready**。
#[derive(Debug, Clone, FromRow)]
pub struct UploadRow {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub object_key: String,
    pub kind: String,
    pub content_type: String,
    pub max_bytes: i64,
    pub size_bytes: Option<i64>,
    pub etag: Option<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub confirmed_at: Option<DateTime<Utc>>,
}

/// 管理后台的用户列表行。
#[derive(Debug, Clone, FromRow)]
pub struct AdminUserRow {
    pub id: Uuid,
    pub handle: String,
    pub email: String,
    pub display_name: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    /// 未撤销且未过期的会话数。封号时要一起清掉。
    pub sessions: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct AdminChannelRow {
    pub id: Uuid,
    pub guild_id: Option<Uuid>,
    pub guild_name: Option<String>,
    pub kind: String,
    pub name: String,
    pub topic: String,
    pub is_private: bool,
    pub last_seq: i64,
    pub members: i64,
    pub messages: i64,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow)]
pub struct AdminPostRow {
    pub id: Uuid,
    pub community_id: Uuid,
    pub community_name: Option<String>,
    pub author_id: Option<Uuid>,
    pub author_handle: Option<String>,
    pub title: String,
    pub status: String,
    pub like_count: i32,
    pub comment_count: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct AdminAuditRow {
    pub id: i64,
    pub actor_id: Option<Uuid>,
    pub actor_handle: Option<String>,
    pub action: String,
    pub target_type: String,
    pub target_id: Option<String>,
    pub detail: Json,
    pub ip: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// 概览用的聚合数字。一次查询取齐，避免首页打十几次库。
#[derive(Debug, Clone, FromRow)]
pub struct OverviewCounts {
    pub users: i64,
    pub users_active: i64,
    pub users_new: i64,
    pub channels: i64,
    pub messages: i64,
    pub messages_new: i64,
    pub posts: i64,
    pub posts_new: i64,
    pub guilds: i64,
    pub certs_active: i64,
    pub uploads_ready: i64,
    pub decisions_blocked: i64,
    pub outbox_pending: i64,
    pub outbox_oldest_secs: Option<f64>,
}

/// 概览图的一条小时桶。
#[derive(Debug, Clone, FromRow)]
pub struct HourlyPoint {
    pub hour: DateTime<Utc>,
    pub messages: i64,
    pub signups: i64,
}

/// 频道成员的角色位图与频道覆盖，权限判定需要的全部输入。
/// 一次查询取齐，避免鉴权路径上出现 N+1。
#[derive(Debug, Clone)]
pub struct PermInputs {
    pub guild_owner_id: Option<Uuid>,
    pub member_role_ids: Vec<Uuid>,
    pub roles: Vec<GuildRoleRow>,
    pub is_channel_member: bool,
    pub overwrites: Vec<OverwriteRow>,
}
