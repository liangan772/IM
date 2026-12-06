//! 错误 → HTTP。统一出口，任何 handler 都只返回 `Result<
//! Json<serde_json::Value>, ApiError>`。
//!
//! 响应体用 RFC 7807（`application/problem+json`）。选它的理由不是「标准好看」，
//! 是它把「给用户看的话」和「给程序判断的类型」分成两个字段：`title` 稳定
//! 可枚举，`detail` 可以随时改文案而不破坏客户端逻辑。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use im_shared::Error;

pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    title: &'static str,
    detail: String,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        code: &'static str,
        title: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code,
            title,
            detail: detail.into(),
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "请求参数不合法",
            detail,
        )
    }

    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "未认证", detail)
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", "无权限", detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "资源不存在", detail)
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", "冲突", detail)
    }

    pub fn too_many(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "请求过于频繁",
            detail,
        )
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "服务内部错误",
            detail,
        )
    }

    /// 503：路由存在，但这个部署没有启用对应能力（没配对象存储、
    /// 没配管理员白名单）。和 404 的区别很清楚——客户端应当隐藏入口，
    /// 而不是以为接口写错了。
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "功能未启用",
            detail,
        )
    }

    /// 502：上游（对象存储）不可用或返回了无法解释的状态。
    /// 用 502 而不是 500，是为了让告警能区分「我们的 bug」和「依赖挂了」。
    pub fn bad_gateway(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
            "上游服务异常",
            detail,
        )
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }
}

/// `sqlx::Error` 直接映射成内部错误。
///
/// 之所以需要这一条：事务的 `commit()` / `begin()` 返回的是 `sqlx::Error`，
/// 不是我们自己的 `Error`。每个调用点都写 `map_err(Error::Db)` 只是噪音，
/// 而且很容易在某一处写成 `map_err(ApiError::internal)` 把真实原因吞掉。
impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::from(Error::Db(e))
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        match e {
            Error::NotFound => ApiError::not_found("资源不存在或已被删除"),
            Error::Unauthorized => ApiError::unauthorized("缺少或无效的凭证"),
            Error::Forbidden => ApiError::forbidden("没有执行该操作的权限"),
            Error::Conflict(msg) => ApiError::conflict(msg),
            Error::Invalid(msg) => ApiError::bad_request(msg),
            // 数据库/缓存/内部错误的原文**不进响应体**：里面可能带 SQL、
            // 表名、连接串。只打日志，对外给一个不透明的短语。
            other => {
                tracing::error!(error = %other, "内部错误");
                ApiError::internal("请稍后重试")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "type": format!("https://im.local/problems/{}", self.code),
            "title": self.title,
            "status": self.status.as_u16(),
            "code": self.code,
            "detail": self.detail,
        });
        (
            self.status,
            [("content-type", "application/problem+json")],
            Json(body),
        )
            .into_response()
    }
}

/// 把 `sqlx` 层抛上来的唯一约束冲突翻译成 409，其余原样。
pub fn from_db(e: Error) -> ApiError {
    if e.is_unique_violation() {
        return ApiError::conflict("资源已存在");
    }
    e.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_error_does_not_leak_details() {
        let e: ApiError = Error::Internal("SELECT * FROM users WHERE secret=1".into()).into();
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !e.detail.contains("SELECT"),
            "内部错误不得把 SQL 泄露给客户端"
        );
    }

    #[test]
    fn invalid_maps_to_400_with_message() {
        let e: ApiError = Error::Invalid("标题不能为空".into()).into();
        assert_eq!(e.status, StatusCode::BAD_REQUEST);
        assert_eq!(e.detail, "标题不能为空");
    }
}
