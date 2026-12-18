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
}
