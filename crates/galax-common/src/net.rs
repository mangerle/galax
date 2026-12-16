//! 部署网络工具：推导本机到目标地址的出站网卡 IP。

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
    use std::net::{IpAddr, Ipv4Addr};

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
