//! HTTPS TLS 握手前 HAProxy PROXY protocol（v1 / v2）前置处理器。
//!
//! # 设计原理（Why）
//! - 挂载至 Pingora 0.9 `Listeners::set_pre_tls_callback`，在 OpenSSL TLS 握手之前执行；
//! - 严禁在校验可信代理前调用 `digest.peer_addr()`，否则会提前固化 `OnceCell` 导致无法写入
//!   真实客户端地址；改为通过 `stream.as_raw_fd()` + `PingoraSocketAddr::from_raw_fd` 读取
//!   底层 TCP 物理对端地址完成白名单核验，通过后再将解析出的源地址写入 `digest.peer_addr`。

use std::os::unix::io::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use galax_common::proxy_protocol::{ProxyProtocolHeader, read_proxy_protocol_exact};
use galax_core::Gateway;
use galax_plugin_schema::ip_pattern::{IpPattern, match_ip};
use log::{debug, warn};
use pingora::listeners::PreTlsProcess;
use pingora::protocols::l4::socket::SocketAddr as PingoraSocketAddr;
use pingora::protocols::l4::stream::Stream as L4Stream;
use pingora::protocols::{GetSocketDigest, SocketDigest};
use pingora::{BError, Error, ErrorType};

/// 挂接于 HTTPS TLS 监听器的 PROXY protocol 入站前置处理器。
pub struct ProxyProtocolPreTls {
    trusted_proxies: Vec<IpPattern>,
    timeout: Duration,
    gateway: Arc<Gateway>,
}

impl ProxyProtocolPreTls {
    /// 创建前置处理器实例。
    pub fn new(trusted_proxies: Vec<IpPattern>, timeout: Duration, gateway: Arc<Gateway>) -> Self {
        Self {
            trusted_proxies,
            timeout,
            gateway,
        }
    }

    fn reject(msg: String) -> BError {
        Error::explain(ErrorType::InvalidHTTPHeader, msg)
    }
}

#[async_trait]
impl PreTlsProcess for ProxyProtocolPreTls {
    async fn process(&self, stream: &mut L4Stream) -> pingora::Result<()> {
        let fd = stream.as_raw_fd();
        let Some(physical_peer) =
            PingoraSocketAddr::from_raw_fd(fd, true).and_then(|addr| addr.as_inet().copied())
        else {
            self.gateway
                .record_proxy_protocol_rejection("https", "missing_peer");
            warn!("HTTPS PROXY protocol 无法获取底层物理对端地址，拒绝连接");
            return Err(Self::reject("无法获取物理对端地址".to_string()));
        };

        let peer_ip = physical_peer.ip();
        if !self
            .trusted_proxies
            .iter()
            .any(|pattern| match_ip(&peer_ip, pattern))
        {
            self.gateway
                .record_proxy_protocol_rejection("https", "untrusted");
            warn!("HTTPS PROXY protocol 拒绝来自非可信代理 [{physical_peer}] 的连接");
            return Err(Self::reject(format!("非可信代理来源: {physical_peer}")));
        }

        let header = match read_proxy_protocol_exact(stream, self.timeout).await {
            Ok(h) => h,
            Err(err) => {
                self.gateway
                    .record_proxy_protocol_rejection("https", "parse_error");
                warn!("HTTPS 解析来自 [{physical_peer}] 的 PROXY protocol 失败: {err}");
                return Err(Self::reject(format!("PROXY protocol 解析失败: {err}")));
            }
        };

        if let ProxyProtocolHeader::Proxied { src, .. } = header {
            // Pingora 0.9.1 的 listening.rs 在调用 PreTlsProcess 前已触发 io.peer_addr()，
            // 会提前固化 SocketDigest::peer_addr 的 OnceCell；这里构造全新 SocketDigest
            // 保留 local_addr 与 original_dst，并写入真实客户端源地址。
            let new_digest = SocketDigest::from_raw_fd(fd);
            if let Some(old) = stream.get_socket_digest() {
                if let Some(local) = old.local_addr().cloned() {
                    let _ = new_digest.local_addr.set(Some(local));
                }
                if let Some(orig) = old.original_dst.get().cloned() {
                    let _ = new_digest.original_dst.set(orig);
                }
            }
            let _ = new_digest.peer_addr.set(Some(PingoraSocketAddr::Inet(src)));
            stream.set_socket_digest(new_digest);
            debug!("HTTPS PROXY protocol 已透传真实客户端地址: {physical_peer} -> {src}");
        }
        Ok(())
    }
}
