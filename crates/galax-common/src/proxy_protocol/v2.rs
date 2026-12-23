//! PROXY protocol v2 二进制协议编解码与 TLV 校验。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{ParseStatus, ParsedProxyProtocol, ProxyProtocolError, ProxyProtocolHeader};

/// PROXY protocol v2 固定 12 字节协议签名。
pub const V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";
/// PROXY protocol v2 固定头部长度（12 字节签名 + 1 字节版本命令 + 1 字节地址族协议 + 2 字节大端长度）。
pub const V2_HEADER_LEN: usize = 16;
/// PROXY protocol v2 地址与 TLV 扩展载荷最大允许字节数（防止恶意超大 TLV 引发 OOM）。
pub const V2_MAX_PAYLOAD_LEN: usize = 1024;

/// PROXY protocol v2 命令：LOCAL（常用于负载均衡健康检查，保留物理连接地址）。
pub(super) const V2_CMD_LOCAL: u8 = 0x20;
/// PROXY protocol v2 命令：PROXY（携带真实客户端与目的地址）。
pub(super) const V2_CMD_PROXY: u8 = 0x21;

/// PROXY protocol v2 地址族/传输协议字节。
pub(super) const V2_FAM_UNSPEC: u8 = 0x00;
pub(super) const V2_FAM_TCP4: u8 = 0x11;
pub(super) const V2_FAM_TCP6: u8 = 0x21;

/// 编码 PROXY protocol v2 二进制头部（跨地址族时自动将 IPv4 提升为 IPv4-mapped IPv6）。
pub fn encode_v2(src: SocketAddr, dst: SocketAddr) -> Vec<u8> {
    let src_ip = src.ip().to_canonical();
    let dst_ip = dst.ip().to_canonical();
    match (src_ip, dst_ip) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            let mut out = Vec::with_capacity(V2_HEADER_LEN + 12);
            out.extend_from_slice(V2_SIGNATURE);
            out.push(V2_CMD_PROXY);
            out.push(V2_FAM_TCP4);
            out.extend_from_slice(&12u16.to_be_bytes());
            out.extend_from_slice(&s.octets());
            out.extend_from_slice(&d.octets());
            out.extend_from_slice(&src.port().to_be_bytes());
            out.extend_from_slice(&dst.port().to_be_bytes());
            out
        }
        _ => {
            let s = match src_ip {
                IpAddr::V6(v6) => v6,
                IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            };
            let d = match dst_ip {
                IpAddr::V6(v6) => v6,
                IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            };
            let mut out = Vec::with_capacity(V2_HEADER_LEN + 36);
            out.extend_from_slice(V2_SIGNATURE);
            out.push(V2_CMD_PROXY);
            out.push(V2_FAM_TCP6);
            out.extend_from_slice(&36u16.to_be_bytes());
            out.extend_from_slice(&s.octets());
            out.extend_from_slice(&d.octets());
            out.extend_from_slice(&src.port().to_be_bytes());
            out.extend_from_slice(&dst.port().to_be_bytes());
            out
        }
    }
}

pub(super) fn parse_v2(buf: &[u8]) -> Result<ParseStatus, ProxyProtocolError> {
    let sig_check = buf.len().min(V2_SIGNATURE.len());
    if buf[..sig_check] != V2_SIGNATURE[..sig_check] {
        return Err(ProxyProtocolError::InvalidSignature);
    }
    if buf.len() < V2_HEADER_LEN {
        return Ok(ParseStatus::Incomplete);
    }
    let ver_cmd = buf[12];
    if ver_cmd != V2_CMD_LOCAL && ver_cmd != V2_CMD_PROXY {
        return Err(ProxyProtocolError::InvalidV2VersionOrCommand { ver_cmd });
    }
    let fam = buf[13];
    let payload_len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
    if payload_len > V2_MAX_PAYLOAD_LEN {
        return Err(ProxyProtocolError::V2PayloadTooLarge {
            len: payload_len,
            max_len: V2_MAX_PAYLOAD_LEN,
        });
    }
    let total_len = V2_HEADER_LEN + payload_len;
    if buf.len() < total_len {
        return Ok(ParseStatus::Incomplete);
    }
    if ver_cmd == V2_CMD_LOCAL || fam == V2_FAM_UNSPEC {
        return Ok(ParseStatus::Complete(ParsedProxyProtocol {
            header: ProxyProtocolHeader::Local,
            consumed: total_len,
        }));
    }
    let payload = &buf[V2_HEADER_LEN..total_len];
    let (header, addr_len) = parse_v2_addrs(fam, payload)?;
    validate_v2_tlvs(&payload[addr_len..])?;
    Ok(ParseStatus::Complete(ParsedProxyProtocol {
        header,
        consumed: total_len,
    }))
}

fn parse_v2_addrs(
    fam: u8,
    payload: &[u8],
) -> Result<(ProxyProtocolHeader, usize), ProxyProtocolError> {
    match fam {
        V2_FAM_TCP4 => {
            if payload.len() < 12 {
                return Err(ProxyProtocolError::InvalidV2Payload {
                    fam,
                    len: payload.len(),
                });
            }
            let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
            let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
            let src_port = u16::from_be_bytes([payload[8], payload[9]]);
            let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
            Ok((
                ProxyProtocolHeader::Proxied {
                    src: SocketAddr::new(IpAddr::V4(src_ip), src_port),
                    dst: SocketAddr::new(IpAddr::V4(dst_ip), dst_port),
                },
                12,
            ))
        }
        V2_FAM_TCP6 => {
            if payload.len() < 36 {
                return Err(ProxyProtocolError::InvalidV2Payload {
                    fam,
                    len: payload.len(),
                });
            }
            let src_octets: [u8; 16] =
                payload[0..16]
                    .try_into()
                    .map_err(|_| ProxyProtocolError::InvalidV2Payload {
                        fam,
                        len: payload.len(),
                    })?;
            let dst_octets: [u8; 16] =
                payload[16..32]
                    .try_into()
                    .map_err(|_| ProxyProtocolError::InvalidV2Payload {
                        fam,
                        len: payload.len(),
                    })?;
            let src_port = u16::from_be_bytes([payload[32], payload[33]]);
            let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
            Ok((
                ProxyProtocolHeader::Proxied {
                    src: SocketAddr::new(IpAddr::V6(Ipv6Addr::from(src_octets)), src_port),
                    dst: SocketAddr::new(IpAddr::V6(Ipv6Addr::from(dst_octets)), dst_port),
                },
                36,
            ))
        }
        _ => Err(ProxyProtocolError::InvalidV2Payload {
            fam,
            len: payload.len(),
        }),
    }
}

/// 严格校验 v2 尾部 TLV 结构（每个 TLV 固定 1 字节类型 + 2 字节大端长度 + 值），防止畸形截断。
fn validate_v2_tlvs(tlvs: &[u8]) -> Result<(), ProxyProtocolError> {
    let mut pos = 0usize;
    while pos < tlvs.len() {
        if pos + 3 > tlvs.len() {
            return Err(ProxyProtocolError::InvalidV2Tlv {
                reason: "TLV 头部不足 3 字节".to_string(),
            });
        }
        let value_len = u16::from_be_bytes([tlvs[pos + 1], tlvs[pos + 2]]) as usize;
        pos = pos.saturating_add(3);
        let next = pos.saturating_add(value_len);
        if next > tlvs.len() {
            return Err(ProxyProtocolError::InvalidV2Tlv {
                reason: format!("TLV 声明长度 {value_len} 超出剩余载荷 {}", tlvs.len() - pos),
            });
        }
        pos = next;
    }
    Ok(())
}
