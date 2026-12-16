//! 客户端 IP 提取共享实现:rate_limit 与 ip_restriction 此前各写一份
//! `trust_x_forwarded_for` + XFF 首项 + X-Real-IP + 回落直连地址的逻辑,
//! 逐字重复——后续修改极易只改一处造成限流/黑白名单口径分叉。收敛于此。

use std::net::IpAddr;

use pingora::proxy::Session;

use crate::context::{PluginCtx, RequestInfo};
use crate::headers::{X_FORWARDED_FOR, X_REAL_IP};

/// 解析请求的真实客户端 IP。
///
/// `trust_x_forwarded_for` 为 false(默认)时仅取 TCP 直连地址(不可伪造);
/// 为 true 时按序尝试 `X-Forwarded-For` 右起首个合法 IP、`X-Real-IP`,都无效再回落
/// 直连地址。TCP 直连地址优先读取 `early_request_filter` 已缓存在 [`PluginCtx::direct_client_ip`]
/// 中的值，避免多插件串联时每插件重复触发 `getpeername` 系统调用。
///
/// 返回 `None`:直连地址不可用(非 IP 套接字等)且无有效代理头。
pub fn resolve_client_ip(
    session: &Session,
    ctx: &PluginCtx,
    trust_x_forwarded_for: bool,
) -> Option<IpAddr> {
    if trust_x_forwarded_for {
        let headers = &session.req_header().headers;
        // X-Forwarded-For 形如 "client, proxy1, proxy2"；在信任代理模式下，
        // 客户端自行伪造的 IP 位于左侧，右起首项由最靠近网关的受信前置代理追加。
        // 从右向左提取首个合法 IP 能够有效抵御客户端在 XFF 最左端伪造内网 IP 的欺骗攻击。
        let forwarded = headers
            .get(&X_FORWARDED_FOR)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.split(',')
                    .rev()
                    .find_map(|p| p.trim().parse::<IpAddr>().ok())
            });
        let real_ip = headers
            .get(&X_REAL_IP)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok());
        forwarded.or(real_ip).or_else(|| direct_ip(session, ctx))
    } else {
        direct_ip(session, ctx)
    }
}

/// TCP 直连地址的 IP 部分：优先复用 [`PluginCtx::direct_client_ip`] 缓存，
/// 未命中（如单测直接构造 Session 未经 `early_request_filter`）时回落 `session.client_addr()`。
#[inline]
fn direct_ip(session: &Session, ctx: &PluginCtx) -> Option<IpAddr> {
    ctx.direct_client_ip().or_else(|| {
        session
            .client_addr()
            .and_then(|addr| addr.as_inet())
            .map(|inet| inet.ip())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn test_parse_xff_rightmost_untrusted_hop() {
        let xff = "10.0.0.1, 203.0.113.195";
        let parsed = xff
            .split(',')
            .rev()
            .find_map(|p| p.trim().parse::<IpAddr>().ok());
        assert_eq!(parsed, Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 195))));
    }

    #[test]
    fn test_parse_xff_single_ip() {
        let xff = "192.168.1.50";
        let parsed = xff
            .split(',')
            .rev()
            .find_map(|p| p.trim().parse::<IpAddr>().ok());
        assert_eq!(parsed, Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))));
    }

    #[test]
    fn test_parse_xff_skips_invalid_trailing_entries() {
        let xff = "192.168.1.50, unknown, for=10.0.0.1";
        let parsed = xff
            .split(',')
            .rev()
            .find_map(|p| p.trim().parse::<IpAddr>().ok());
        assert_eq!(parsed, Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))));
    }
}
