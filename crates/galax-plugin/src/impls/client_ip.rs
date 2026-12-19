//! 客户端 IP 提取共享实现：rate_limit、ip_restriction 与 concurrency_limit 统一复用。
//!
//! # 设计原理（Why）
//! 代理头完全由客户端可控，只有在直连对端属于配置的受信代理时才允许读取。
//! 本模块先校验直连地址命中 `trusted_proxies`，再从右向左跳过受信代理链路提取
//! 首个非受信 IP 作为真实客户端，防止直连客户端伪造 `X-Forwarded-For` /
//! `X-Real-IP` 绕过 IP 白黑名单或限流。

use std::net::IpAddr;

use galax_plugin_schema::ip_pattern::{IpPattern, match_ip};
use pingora::proxy::Session;

use crate::context::{PluginCtx, RequestInfo};
use crate::headers::{X_FORWARDED_FOR, X_REAL_IP};

/// 判断 IP 是否属于受信代理网段。
#[inline]
pub(crate) fn is_trusted_proxy(ip: IpAddr, trusted_proxies: &[IpPattern]) -> bool {
    trusted_proxies.iter().any(|pattern| match_ip(&ip, pattern))
}

/// 解析请求的真实客户端 IP。
///
/// - `trust_x_forwarded_for` 为 `false` 或 `trusted_proxies` 为空时仅取 TCP 直连地址；
/// - 开启信任时，先校验直连地址命中 `trusted_proxies`，未命中则忽略全部代理头并回落
///   直连地址，防止客户端直接伪造代理头；
/// - 直连为受信代理时，按 `X-Forwarded-For` 从右向左跳过受信代理地址，取首个非受信
///   IP；无有效结果时再尝试 `X-Real-IP`，最终回落直连地址。
pub fn resolve_client_ip(
    session: &Session,
    ctx: &PluginCtx,
    trust_x_forwarded_for: bool,
    trusted_proxies: &[IpPattern],
) -> Option<IpAddr> {
    let direct = direct_ip(session, ctx);
    if !trust_x_forwarded_for || trusted_proxies.is_empty() {
        return direct;
    }
    let peer = direct?;
    if !is_trusted_proxy(peer, trusted_proxies) {
        return Some(peer);
    }

    let headers = &session.req_header().headers;
    for value in headers.get_all(X_FORWARDED_FOR).iter().rev() {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(',').rev() {
            if let Ok(ip) = part.trim().parse::<IpAddr>()
                && !is_trusted_proxy(ip, trusted_proxies)
            {
                return Some(ip);
            }
        }
    }
    if let Some(real_ip) = headers
        .get(X_REAL_IP)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
        && !is_trusted_proxy(real_ip, trusted_proxies)
    {
        return Some(real_ip);
    }
    Some(peer)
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
    use crate::context::{PluginState, RequestCoreView};
    use crate::impls::ip_restriction::parse_ip_pattern;
    use std::net::Ipv4Addr;

    fn patterns(raw: &[&str]) -> Vec<IpPattern> {
        raw.iter()
            .map(|value| parse_ip_pattern(value).expect("测试 CIDR 应合法"))
            .collect()
    }

    #[test]
    fn test_parse_xff_rightmost_untrusted_hop() {
        let trusted = patterns(&["10.0.0.0/8"]);
        let xff = "203.0.113.195, 10.0.0.1";
        let client = xff
            .split(',')
            .rev()
            .filter_map(|part| part.trim().parse::<IpAddr>().ok())
            .find(|ip| !is_trusted_proxy(*ip, &trusted));
        assert_eq!(client, Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 195))));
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

    #[tokio::test]
    async fn untrusted_direct_peer_cannot_spoof_forwarded_headers() {
        let raw = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Forwarded-For: 198.51.100.7\r\nX-Real-IP: 198.51.100.8\r\n\r\n";
        let session = crate::impls::test_support::mock_session(raw).await;
        let mut ctx_state = PluginState::default();
        let ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        let trusted = patterns(&["10.0.0.0/8"]);
        // mock session 无直连地址:受信模式下缺少对端信息应回落 None,不得采信伪造头
        assert_eq!(resolve_client_ip(&session, &ctx, true, &trusted), None);
    }

    #[tokio::test]
    async fn trusted_direct_peer_extracts_leftmost_untrusted_client() {
        let raw = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Forwarded-For: 203.0.113.9, 10.0.0.5\r\n\r\n";
        let session = crate::impls::test_support::mock_session(raw).await;
        let mut ctx_state = PluginState::default();
        let direct = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let view = RequestCoreView {
            direct_client_ip: Some(direct),
            client_ip_addr: Some(direct),
            ..Default::default()
        };
        let ctx = PluginCtx::new(view, &mut ctx_state);
        let trusted = patterns(&["10.0.0.0/8"]);
        assert_eq!(
            resolve_client_ip(&session, &ctx, true, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)))
        );
        assert_eq!(
            resolve_client_ip(&session, &ctx, false, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
        );
    }
}
