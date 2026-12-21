//! 部署网络工具：推导本机到目标地址的出站网卡 IP 与节点地址安全判定。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 判断节点上报的 IP 是否允许作为控制台运行态查询目标。
///
/// # 设计原理（Why）
/// 控制台会携带共享节点令牌向该 IP 发起 HTTP 请求。若允许回环、链路本地、
/// 组播、保留段及 NAT64 映射段，持有令牌的攻击者可通过伪造心跳发起 SSRF 或访问
/// 云元数据地址。内网私网地址（RFC1918、IPv6 ULA）在企业自建部署中合法，予以保留；
/// IPv4-mapped IPv6 会先规范化为 IPv4 再判定，防止绕过。
pub fn is_safe_node_report_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => is_safe_ipv4(v4),
        IpAddr::V6(v6) => is_safe_ipv6(v6),
    }
}

fn is_safe_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || octets[0] == 0
        || octets[0] >= 240)
}

fn is_safe_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_unicast_link_local() {
        return false;
    }
    let segments = ip.segments();
    // 禁止 IPv4-compatible（::/96）、NAT64（64:ff9b::/96 与 64:ff9b:1::/48）等
    // 可映射到 IPv4 的特例前缀，防止通过地址转换绕过 IPv4 禁用网段检查。
    if segments[..6].iter().all(|segment| *segment == 0) {
        return false;
    }
    if segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0]
        || segments[..5] == [0x0064, 0xff9b, 0x0001, 0, 0]
    {
        return false;
    }
    true
}

/// 判断 IP 是否属于链路本地、云元数据、未指定、组播或 NAT64 映射段（先规范化 IPv4-mapped IPv6）。
pub fn is_forbidden_metadata_or_link_local_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
                || v4.octets()[0] >= 240
        }
        IpAddr::V6(v6) => {
            if v6.is_unicast_link_local() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            let segments = v6.segments();
            (segments[..6].iter().all(|s| *s == 0) && !v6.is_loopback())
                || segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0]
                || segments[..5] == [0x0064, 0xff9b, 0x0001, 0, 0]
        }
    }
}

/// 异步出站 URL 安全校验选项（收敛 SSRF、协议约束与 DNS Rebinding 校验至单一权威入口）。
#[derive(Debug, Clone, Copy)]
pub struct OutboundUrlPolicy<'a> {
    pub label: &'a str,
    pub allow_plain_http: bool,
    pub allow_http_loopback: bool,
    pub resolve_dns: bool,
}

/// 校验出站 URL（协议、禁用 userinfo、IP 字面量及可选异步 DNS 解析全量记录校验防 DNS Rebinding）。
///
/// # Errors
/// URL 非法、协议不允许、含 userinfo 或主机/DNS 解析结果命中链路本地/云元数据/未指定/组播段时返回中文错误。
pub async fn validate_outbound_url(
    raw: &str,
    policy: OutboundUrlPolicy<'_>,
) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed =
        url::Url::parse(trimmed).map_err(|err| format!("{} URL 非法: {err}", policy.label))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{} URL 禁止包含 userinfo 凭据", policy.label));
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("{} URL 缺少主机名", policy.label));
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = clean_host.eq_ignore_ascii_case("localhost")
        || clean_host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());

    match parsed.scheme() {
        "https" => {}
        "http" if policy.allow_plain_http || (policy.allow_http_loopback && is_loopback) => {}
        other => {
            return Err(format!(
                "{} 不允许协议 {other}（仅允许 HTTPS{}）",
                policy.label,
                if policy.allow_http_loopback {
                    " 或本机回环 HTTP"
                } else {
                    ""
                }
            ));
        }
    }

    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_forbidden_metadata_or_link_local_ip(ip) {
            return Err(format!(
                "{} 禁止指向链路本地/云元数据/未指定地址: {ip}",
                policy.label
            ));
        }
        return Ok(trimmed.to_string());
    }

    if policy.resolve_dns {
        let port = parsed.port_or_known_default().unwrap_or(443);
        if let Ok(addrs) = tokio::net::lookup_host((clean_host, port)).await {
            for addr in addrs {
                if is_forbidden_metadata_or_link_local_ip(addr.ip()) {
                    return Err(format!(
                        "{} 域名 [{clean_host}] 解析到受禁地址 [{}]（防 DNS Rebinding）",
                        policy.label,
                        addr.ip()
                    ));
                }
            }
        }
    }

    Ok(trimmed.to_string())
}

/// 通过 UDP connect 路由选择推导本机到目标地址的出站网卡 IP（不发送数据包）。
fn local_ip_for_peer(peer: std::net::SocketAddr) -> Option<std::net::IpAddr> {
    use std::net::UdpSocket;
    let bind_addr = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr).ok()?;
    socket.connect(peer).ok()?;
    socket.local_addr().ok().map(|local| local.ip())
}

/// 推导到指定 IP 地址的本机出站网卡 IP。
pub fn detect_local_ip_for_ip(ip: std::net::IpAddr, port: u16) -> Option<std::net::IpAddr> {
    local_ip_for_peer(std::net::SocketAddr::new(ip, port))
}

/// 解析 URL 并异步解析主机名，推导本机到目标地址的出站网卡 IP。
///
/// 使用异步 DNS 解析避免在 Tokio 工作线程上执行阻塞 DNS 查询。
pub async fn detect_local_ip_for_url(url: &str) -> Option<std::net::IpAddr> {
    use std::net::{IpAddr, SocketAddr};
    let parsed = url::Url::parse(url).ok()?;
    let port = parsed.port_or_known_default()?;
    let candidates: Vec<SocketAddr> = match parsed.host()? {
        url::Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        url::Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        url::Host::Domain(domain) => tokio::net::lookup_host((domain, port))
            .await
            .ok()?
            .collect(),
    };
    candidates.into_iter().find_map(local_ip_for_peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn safe_node_report_ip_blocks_ssrf_targets_and_allows_private_clusters() {
        for blocked in [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::a9fe:a9fe",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().expect("测试 IP 应合法");
            assert!(!is_safe_node_report_ip(ip), "应拒绝特殊地址 {blocked}");
        }
        for allowed in [
            "10.0.0.11",
            "192.168.1.20",
            "172.16.0.5",
            "203.0.113.10",
            "fd00::10",
        ] {
            let ip: IpAddr = allowed.parse().expect("测试 IP 应合法");
            assert!(is_safe_node_report_ip(ip), "应允许节点地址 {allowed}");
        }
        assert!(!is_safe_node_report_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_safe_node_report_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[tokio::test]
    async fn detect_local_ip_for_loopback_url_returns_loopback() {
        let ip = detect_local_ip_for_url("http://127.0.0.1:9001")
            .await
            .expect("loopback 路由应可推导");
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn detect_local_ip_rejects_invalid_url() {
        assert!(detect_local_ip_for_url("not-a-url").await.is_none());
    }

    #[tokio::test]
    async fn validate_outbound_url_enforces_scheme_userinfo_and_metadata_ip() {
        let https_only = OutboundUrlPolicy {
            label: "测试目标",
            allow_plain_http: false,
            allow_http_loopback: true,
            resolve_dns: false,
        };
        assert!(
            validate_outbound_url("http://example.com", https_only)
                .await
                .is_err()
        );
        assert!(
            validate_outbound_url("http://127.0.0.1:8080/", https_only)
                .await
                .is_ok()
        );
        assert!(
            validate_outbound_url("https://user:pass@example.com", https_only)
                .await
                .is_err()
        );
        assert!(
            validate_outbound_url("https://169.254.169.254/latest", https_only)
                .await
                .is_err()
        );
        assert!(
            validate_outbound_url("https://[::ffff:169.254.169.254]/", https_only)
                .await
                .is_err()
        );
        assert!(
            validate_outbound_url("https://[64:ff9b::a9fe:a9fe]/", https_only)
                .await
                .is_err()
        );
        assert!(
            validate_outbound_url("https://10.0.0.8:8443/", https_only)
                .await
                .is_ok()
        );
    }
}
