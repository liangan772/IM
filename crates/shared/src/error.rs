use thiserror::Error;

/// 跨层错误。仓储/缓存返回这个类型，HTTP 层再映射成 RFC 7807。
#[derive(Debug, Error)]
pub enum Error {
    #[error("资源不存在")]
    NotFound,

    #[error("冲突：{0}")]
    Conflict(String),

    #[error("未认证")]
    Unauthorized,

    #[error("无权限")]
    Forbidden,

    #[error("参数不合法：{0}")]
    Invalid(String),

    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),

    #[error("缓存错误：{0}")]
    Cache(String),

    #[error("内部错误：{0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Error::Conflict(msg.into())
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Error::Internal(msg.into())
    }

    /// 是否为「唯一约束冲突」。仓储用它把 PG 的 23505 翻译成 Conflict。
    pub fn is_unique_violation(&self) -> bool {
        match self {
            Error::Db(sqlx::Error::Database(e)) => e.code().as_deref() == Some("23505"),
            _ => false,
        }
    }
}
