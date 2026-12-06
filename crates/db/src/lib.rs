//! 数据库层。所有 SQL 都在这里，上层不允许出现裸 `sqlx::query`。
//!
//! 三条硬规则：
//! 1. **不使用 ORM**。SQL 直接写，能看懂执行计划，能加 `FOR UPDATE SKIP LOCKED`。
//! 2. **事务边界在仓储层**。跨表的原子操作（追加消息 + 写 outbox + 记风控判决）
//!    必须在一个 `PgConnection` 事务里完成，所以这类函数签名收 `&mut PgConnection`。
//! 3. **索引友好**。所有按 `channel_id, seq` 的查询都走 `messages_channel_seq_idx`，
//!    分页用游标不走 OFFSET。

pub mod models;
pub mod pool;
pub mod repo;

pub use models::*;
pub use pool::Db;
