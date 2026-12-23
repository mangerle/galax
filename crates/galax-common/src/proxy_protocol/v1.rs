//! PROXY protocol v1 文本协议编解码。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{ParseStatus, ParsedProxyProtocol, ProxyProtocolError, ProxyProtocolHeader};

/// PROXY protocol v1 文本前缀。
pub const V1_PREFIX: &[u8] = b"PROXY ";
/// PROXY protocol v1 规范最大报文长度（含末尾 `\r\n`）。
pub const V1_MAX_LEN: usize = 107;

/// 编码 PROXY protocol v1 文本头部。
///
/// # Errors
/// 规范化后的 `src` 与 `dst` 一方为 IPv4 另一方为 IPv6 时返回错误。
pub fn encode_v1(src: SocketAddr, dst: SocketAddr) -> Result<Vec<u8>, ProxyProtocolError> {
    let src_ip = src.ip().to_canonical();
    let dst_ip = dst.ip().to_canonical();
    let proto = match (src_ip, dst_ip) {
        (IpAddr::V4(_), IpAddr::V4(_)) => "TCP4",
        (IpAddr::V6(_), IpAddr::V6(_)) => "TCP6",
        _ => return Err(ProxyProtocolError::AddressFamilyMismatch { src, dst }),
    };
    let line = format!(
        "PROXY {proto} {src_ip} {dst_ip} {} {}\r\n",
        src.port(),
        dst.port()
    );
    Ok(line.into_bytes())
}

pub(super) fn parse_v1(buf: &[u8]) -> Result<ParseStatus, ProxyProtocolError> {
    let prefix_check = buf.len().min(V1_PREFIX.len());
    if buf[..prefix_check] != V1_PREFIX[..prefix_check] {
        return Err(ProxyProtocolError::InvalidSignature);
    }
    let inspect_len = buf.len().min(V1_MAX_LEN);
    let Some(lf_pos) = buf[..inspect_len].iter().position(|&b| b == b'\n') else {
        if buf.len() >= V1_MAX_LEN {
            return Err(ProxyProtocolError::V1TooLong {
                max_len: V1_MAX_LEN,
            });
        }
        return Ok(ParseStatus::Incomplete);
    };
    if lf_pos == 0 || buf[lf_pos - 1] != b'\r' {
        return Err(ProxyProtocolError::InvalidV1 {
            reason: "行结尾必须是 CRLF (\\r\\n)".to_string(),
        });
    }
    let consumed = lf_pos + 1;
    let line =
        std::str::from_utf8(&buf[..lf_pos - 1]).map_err(|_| ProxyProtocolError::InvalidV1 {
            reason: "包含非 UTF-8 字节".to_string(),
        })?;
    let mut parts = line.split(' ');
    let _prefix = parts.next();
    let proto = parts.next().ok_or_else(|| ProxyProtocolError::InvalidV1 {
        reason: "缺少协议字段".to_string(),
    })?;
    if proto == "UNKNOWN" {
        return Ok(ParseStatus::Complete(ParsedProxyProtocol {
            header: ProxyProtocolHeader::Local,
            consumed,
        }));
    }
    let (src_s, dst_s, sport_s, dport_s) = (parts.next(), parts.next(), parts.next(), parts.next());
    if parts.next().is_some() {
        return Err(ProxyProtocolError::InvalidV1 {
            reason: "字段数量超出规范要求".to_string(),
        });
    }
    let (Some(src_s), Some(dst_s), Some(sport_s), Some(dport_s)) = (src_s, dst_s, sport_s, dport_s)
    else {
        return Err(ProxyProtocolError::InvalidV1 {
            reason: "缺少源或目的地址/端口字段".to_string(),
        });
    };
    let sport = parse_port(sport_s)?;
    let dport = parse_port(dport_s)?;
    let (src_ip, dst_ip) = parse_v1_ip_pair(proto, src_s, dst_s)?;
    Ok(ParseStatus::Complete(ParsedProxyProtocol {
        header: ProxyProtocolHeader::Proxied {
            src: SocketAddr::new(src_ip, sport),
            dst: SocketAddr::new(dst_ip, dport),
        },
        consumed,
    }))
}

fn parse_v1_ip_pair(
    proto: &str,
    src_s: &str,
    dst_s: &str,
) -> Result<(IpAddr, IpAddr), ProxyProtocolError> {
    match proto {
        "TCP4" => {
            Ok((
                IpAddr::V4(src_s.parse::<Ipv4Addr>().map_err(|_| {
                    ProxyProtocolError::InvalidV1 {
                        reason: format!("非法 IPv4 源地址: {src_s}"),
                    }
                })?),
                IpAddr::V4(dst_s.parse::<Ipv4Addr>().map_err(|_| {
                    ProxyProtocolError::InvalidV1 {
                        reason: format!("非法 IPv4 目的地址: {dst_s}"),
                    }
                })?),
            ))
        }
        "TCP6" => {
            Ok((
                IpAddr::V6(src_s.parse::<Ipv6Addr>().map_err(|_| {
                    ProxyProtocolError::InvalidV1 {
                        reason: format!("非法 IPv6 源地址: {src_s}"),
                    }
                })?),
                IpAddr::V6(dst_s.parse::<Ipv6Addr>().map_err(|_| {
                    ProxyProtocolError::InvalidV1 {
                        reason: format!("非法 IPv6 目的地址: {dst_s}"),
                    }
                })?),
            ))
        }
        other => Err(ProxyProtocolError::InvalidV1 {
            reason: format!("不支持的 v1 协议类型: {other}"),
        }),
    }
}

fn parse_port(raw: &str) -> Result<u16, ProxyProtocolError> {
    raw.parse::<u16>()
        .map_err(|_| ProxyProtocolError::InvalidV1 {
            reason: format!("非法端口值: {raw}"),
        })
}
