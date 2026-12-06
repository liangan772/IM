//! 纯领域逻辑层：零 IO、零异步。
//!
//! 这一层是全系统唯一允许「写业务判断」的地方：权限、证书 gate、热度、
//! 风控规则求值与聚合。任何需要数据库或网络的判断都必须放到上层，
//! 否则这些函数将无法被穷举测试。

pub mod certcode;
pub mod gate;
pub mod perm;
pub mod risk;
pub mod score;
