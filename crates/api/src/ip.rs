//! 客户端来源提取器：IP 与设备标识。
//!
//! 这两样东西都**不是身份**，不能用来鉴权。它们只服务于限流：让「同一个人
//! 开一万个账号」和「同一个账号在一台设备上刷屏」这两种行为付出代价。
//!
//! 所以这里的每个提取器都必须能表达「不知道」——`None` 而不是某个默认值。
//! 猜一个值会让限流器把不相关的人串在一起（最坏的情况是所有人共享一个
//! 伪造出来的 IP，一次刷屏就把全站限死）。

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;

use crate::state::Ctx;

/// 客户端 IP。无法判定时为 `None`。
///
/// 判定逻辑全部在 `im_shared::net::client_ip`（纯函数、可穷举单测）。
/// 这里只负责把两样输入凑齐：TCP 对端地址与 `X-Forwarded-For`。
///
/// **拿不到对端地址的情况是真实存在的**：单测里没有 listener、unix socket
/// 上没有 IP、或者部署时忘了 `into_make_service_with_connect_info`。最后一种
/// 是配置错误，但它的后果必须是「IP 限流失效」而不是「全站 500」。
pub struct ClientIp(pub Option<IpAddr>);

impl ClientIp {
    pub fn as_str(&self) -> Option<String> {
        self.0.map(|ip| ip.to_string())
    }
}

impl FromRequestParts<Ctx> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Ctx,
    ) -> std::result::Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        let xff = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok());

        Ok(ClientIp(im_shared::net::client_ip(
            peer,
            xff,
            state.cfg.trusted(),
        )))
    }
}

/// 设备标识。来自 `X-Device-Id`，由客户端生成。
///
/// # 这不是安全边界
///
/// 客户端可以随便换一个 ID 绕过设备维度限流。它的正当用途是「同一账号的
/// 多端公平性」——一台设备刷屏不该把其他端一起拖下水。真正的安全边界是
/// 用户维度与 IP 维度。
///
/// 校验字符集与长度：这个值会进 Redis 键名，带空格、冒号或换行的键会让
/// 键空间变得难以排查，也给了「用超长键撑爆内存」的机会。
pub struct DeviceId(pub Option<String>);

const DEVICE_ID_MAX: usize = 64;

impl FromRequestParts<Ctx> for DeviceId {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &Ctx,
    ) -> std::result::Result<Self, Self::Rejection> {
        let raw = parts
            .headers
            .get("x-device-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim);

        let Some(raw) = raw else {
            return Ok(DeviceId(None));
        };
        if raw.is_empty()
            || raw.len() > DEVICE_ID_MAX
            || !raw
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            // 不合法的设备 ID 当作「没带」而不是报错：它本来就是个提示性
            // 字段，为了它让整个发消息请求失败不值得。
            return Ok(DeviceId(None));
        }
        Ok(DeviceId(Some(raw.to_string())))
    }
}
