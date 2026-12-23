//! L4 连接握手阶段辅助逻辑（入站 PROXY protocol 消费、TLS SNI 窥探与出站 PROXY protocol 透传）。
//!
//! # 设计原理（Why）
//! - 将与双向数据转发正交的建连握手步骤从 `l4/mod.rs` 剥离，使 `L4ProxyApp::handle_stream`
//!   保持主干清晰、单一职责（入站校验 -> SNI 识别 -> 路由拨号 -> 出站透传 -> 双向转发）；
//! - 三个函数均面向泛型 `AsyncRead` / `AsyncWrite`，零额外堆分配或中间层抽象，便于直接单测。

use std::net::SocketAddr;
use std::time::Duration;

use galax_common::proxy_protocol::{
    ProxyProtocolHeader, encode_proxy_protocol, read_proxy_protocol_exact,
};
use galax_model::ProxyProtocolVersion;
use galax_plugin_schema::ip_pattern::{IpPattern, match_ip};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use super::sni::{SniParseResult, extract_sni_from_client_hello};
use crate::metrics::GatewayMetrics;

/// TLS ClientHello 预读缓冲最大字节数（16 KiB，覆盖 RFC 8446 单个 TLS Record 上限）。
const MAX_SNI_PEEK_BYTES: usize = 16 * 1024;
/// TLS ClientHello 预读超时（防止慢速空连接占满文件描述符）。
const SNI_PEEK_TIMEOUT: Duration = Duration::from_secs(3);

/// 单个 L4 监听端口的入站 PROXY protocol 解析策略（静态启动期固化，运行期只读零锁）。
#[derive(Debug, Clone)]
pub struct L4InboundProxyProtocol {
    pub trusted_proxies: Vec<IpPattern>,
    pub timeout: Duration,
}

/// 经入站 PROXY protocol 解析后的有效源/目的地址。
#[derive(Debug, Clone, Copy)]
pub(super) struct EffectiveAddrs {
    pub src: Option<SocketAddr>,
    pub dst: Option<SocketAddr>,
}

/// TLS SNI 窥探输出：已预读且必须原样转发给上游的原始字节 + 识别到的 SNI 主机名。
pub(super) struct SniSniffOutcome {
    pub peek_buf: Vec<u8>,
    pub sni: Option<String>,
}

/// 校验物理对端是否命中可信代理白名单并精确消费入站 PROXY protocol 头部。
///
/// 返回 `None` 表示连接来源非法或头部解析失败，调用方应立即关闭连接；
/// 未配置入站 PROXY protocol 时直接透传物理地址。
pub(super) async fn resolve_inbound_proxy_protocol<R>(
    listen_port: u16,
    policy: Option<&L4InboundProxyProtocol>,
    physical_peer: Option<SocketAddr>,
    physical_local: Option<SocketAddr>,
    downstream: &mut R,
    metrics: Option<&GatewayMetrics>,
) -> Option<EffectiveAddrs>
where
    R: AsyncRead + Unpin,
{
    let Some(pp_cfg) = policy else {
        return Some(EffectiveAddrs {
            src: physical_peer,
            dst: physical_local,
        });
    };

    let Some(peer) = physical_peer else {
        if let Some(m) = metrics {
            m.record_proxy_protocol_rejection("l4", "missing_peer");
        }
        log::warn!("L4 端口 [{listen_port}] 开启 PROXY protocol 但无法获取物理对端地址，已拒绝");
        return None;
    };
    let peer_ip = peer.ip();
    if !pp_cfg
        .trusted_proxies
        .iter()
        .any(|pattern| match_ip(&peer_ip, pattern))
    {
        if let Some(m) = metrics {
            m.record_proxy_protocol_rejection("l4", "untrusted");
        }
        log::warn!("L4 端口 [{listen_port}] 拒绝来自非可信代理 [{peer}] 的 PROXY protocol 连接");
        return None;
    }

    match read_proxy_protocol_exact(downstream, pp_cfg.timeout).await {
        Ok(ProxyProtocolHeader::Proxied { src, dst }) => Some(EffectiveAddrs {
            src: Some(src),
            dst: Some(dst),
        }),
        Ok(ProxyProtocolHeader::Local) => Some(EffectiveAddrs {
            src: physical_peer,
            dst: physical_local,
        }),
        Err(err) => {
            if let Some(m) = metrics {
                m.record_proxy_protocol_rejection("l4", "parse_error");
            }
            log::warn!("L4 端口 [{listen_port}] 解析来自 [{peer}] 的 PROXY protocol 失败: {err}");
            None
        }
    }
}

/// 在超时与缓冲上限内预读下游 TLS `ClientHello` 并尝试提取 SNI 主机名。
///
/// 返回 `None` 表示下游在窥探完成前提前断开、超时或发生 I/O 读错误，调用方应中止会话。
pub(super) async fn sniff_tls_sni<R>(
    listen_port: u16,
    downstream: &mut R,
) -> Option<SniSniffOutcome>
where
    R: AsyncRead + Unpin,
{
    let mut peek_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let deadline = Instant::now() + SNI_PEEK_TIMEOUT;

    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            log::debug!("L4 端口 [{listen_port}] 等待 TLS ClientHello 超时");
            return Some(SniSniffOutcome {
                peek_buf,
                sni: None,
            });
        }
        match tokio::time::timeout(remain, downstream.read(&mut tmp)).await {
            Ok(Ok(0)) => return None,
            Ok(Ok(n)) => {
                let take = n.min(MAX_SNI_PEEK_BYTES.saturating_sub(peek_buf.len()));
                peek_buf.extend_from_slice(&tmp[..take]);
                match extract_sni_from_client_hello(&peek_buf) {
                    SniParseResult::Found(host) => {
                        return Some(SniSniffOutcome {
                            peek_buf,
                            sni: Some(host),
                        });
                    }
                    SniParseResult::Incomplete if peek_buf.len() < MAX_SNI_PEEK_BYTES => {
                        continue;
                    }
                    SniParseResult::NotTls | SniParseResult::NoSni | SniParseResult::Incomplete => {
                        return Some(SniSniffOutcome {
                            peek_buf,
                            sni: None,
                        });
                    }
                }
            }
            Ok(Err(_)) | Err(_) => return None,
        }
    }
}

/// 若路由开启出站 PROXY protocol，先于首包/ClientHello 向上游写入编码后的头部。
///
/// 返回 `false` 表示缺少源地址、编码失败或写入失败，调用方应中止转发。
pub(super) async fn send_outbound_proxy_protocol(
    route_id: &str,
    version: Option<ProxyProtocolVersion>,
    addrs: EffectiveAddrs,
    upstream: &mut TcpStream,
) -> bool {
    let Some(version) = version else {
        return true;
    };
    let Some(src) = addrs.src else {
        log::warn!("L4 路由 [{route_id}] 配置了出站 PROXY protocol 但缺少源地址，已拒绝转发");
        return false;
    };
    let dst = addrs
        .dst
        .or_else(|| upstream.peer_addr().ok())
        .unwrap_or(src);
    let encoded = match encode_proxy_protocol(version, src, dst) {
        Ok(bytes) => bytes,
        Err(err) => {
            log::warn!("L4 路由 [{route_id}] 编码出站 PROXY protocol 失败: {err}");
            return false;
        }
    };
    upstream.write_all(&encoded).await.is_ok()
}
