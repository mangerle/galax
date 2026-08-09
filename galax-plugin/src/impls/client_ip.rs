//! 客户端 IP 提取共享实现:rate_limit 与 ip_restriction 此前各写一份
//! `trust_x_forwarded_for` + XFF 首项 + X-Real-IP + 回落直连地址的逻辑,
//! 逐字重复——后续修改极易只改一处造成限流/黑白名单口径分叉。收敛于此。

use pingora::proxy::Session;

/// 解析请求的真实客户端 IP。
///
/// `trust_x_forwarded_for` 为 false(默认)时仅取 TCP 直连地址(不可伪造);
/// 为 true 时按序尝试 `X-Forwarded-For` 首个 IP、`X-Real-IP`,都无效再回落
/// 直连地址。代理头值必须能解析为合法 [`std::net::IpAddr`]:
/// - rate_limit 侧:垃圾 XFF 值(攻击者随机字符串)此前直接作为限流 key,
///   攻击者可轮换值绕过单桶配额;校验后回落真实 IP 桶,配额按真实客户端生效;
/// - ip_restriction 侧:解析失败即不命中,与直连地址行为一致。
///
/// 返回 `None`:直连地址不可用(非 IP 套接字等)且无有效代理头。
pub fn resolve_client_ip(
    session: &Session,
    trust_x_forwarded_for: bool,
) -> Option<std::net::IpAddr> {
    if trust_x_forwarded_for {
        let headers = &session.req_header().headers;
        // X-Forwarded-For 形如 "client, proxy1, proxy2",取第一个即真实客户端
        let forwarded = headers
            .get("X-Forwarded-For")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .and_then(|s| s.parse::<std::net::IpAddr>().ok());
        let real_ip = headers
            .get("X-Real-IP")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<std::net::IpAddr>().ok());
        forwarded.or(real_ip).or_else(|| direct_ip(session))
    } else {
        direct_ip(session)
    }
}

/// TCP 直连地址的 IP 部分(Pingora 的 SocketAddr 是 Inet/Unix 枚举,
/// `as_inet` 取出标准库 IP 套接字)。
fn direct_ip(session: &Session) -> Option<std::net::IpAddr> {
    session
        .client_addr()
        .and_then(|addr| addr.as_inet())
        .map(|inet| inet.ip())
}
