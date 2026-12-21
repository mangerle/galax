//! 零依赖 TLS ClientHello SNI 域名窥探器（RFC 5246 / RFC 8446）。
//!
//! # 设计原理（Why）
//! L4 TLS 透传代理不终结 TLS，仅需在连接建立后的首个 Record 中只读解析
//! `server_name (0x0000)` 扩展以决定路由目标；所有切片访问均经显式边界检查，
//! 面对恶意构造的畸形报文、截断分片或非 TLS 明文协议绝不 panic，安全返回解析状态。

/// TLS ClientHello SNI 窥探结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SniParseResult {
    /// 成功提取到规范化（小写）SNI 域名。
    Found(String),
    /// 当前缓冲字节尚不足以完成完整 ClientHello 解析，需继续读取更多字节。
    Incomplete,
    /// 首字节或协议结构不符合 TLS Handshake Record，判定为非 TLS 流量。
    NotTls,
    /// 完整的 ClientHello 中未携带 SNI 扩展。
    NoSni,
}

/// 从预读缓冲中只读解析 TLS ClientHello 的 SNI 域名。
pub fn extract_sni_from_client_hello(buf: &[u8]) -> SniParseResult {
    // TLS Record Header 固定 5 字节：[content_type(1)][version(2)][length(2)]
    if buf.len() < 5 {
        return SniParseResult::Incomplete;
    }
    // 0x16 = Handshake
    if buf[0] != 0x16 {
        return SniParseResult::NotTls;
    }
    // 主版本号必须为 0x03（SSL 3.0 / TLS 1.0~1.3 Record Layer 均为 0x03xx）
    if buf[1] != 0x03 {
        return SniParseResult::NotTls;
    }
    let record_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    let record_end = 5usize.saturating_add(record_len);
    if buf.len() < record_end {
        return SniParseResult::Incomplete;
    }

    let record = &buf[5..record_end];
    // Handshake Header 固定 4 字节：[handshake_type(1)][length(3)]
    if record.len() < 4 {
        return SniParseResult::NotTls;
    }
    // 0x01 = ClientHello
    if record[0] != 0x01 {
        return SniParseResult::NotTls;
    }
    let hs_len = ((record[1] as usize) << 16) | ((record[2] as usize) << 8) | (record[3] as usize);
    let hs_end = 4usize.saturating_add(hs_len);
    if record.len() < hs_end {
        return SniParseResult::Incomplete;
    }

    let body = &record[4..hs_end];
    // ClientHello 固定头部：client_version(2) + random(32) = 34 字节
    let mut pos = 34usize;
    if body.len() < pos + 1 {
        return SniParseResult::NotTls;
    }

    // 跳过 session_id
    let session_id_len = body[pos] as usize;
    pos = pos.saturating_add(1).saturating_add(session_id_len);
    if body.len() < pos + 2 {
        return SniParseResult::NotTls;
    }

    // 跳过 cipher_suites
    let cipher_suites_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos = pos.saturating_add(2).saturating_add(cipher_suites_len);
    if body.len() < pos + 1 {
        return SniParseResult::NotTls;
    }

    // 跳过 compression_methods
    let comp_len = body[pos] as usize;
    pos = pos.saturating_add(1).saturating_add(comp_len);
    if pos == body.len() {
        return SniParseResult::NoSni;
    }
    if body.len() < pos + 2 {
        return SniParseResult::NotTls;
    }

    // 解析 extensions
    let ext_total_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    let ext_end = pos.saturating_add(ext_total_len);
    if body.len() < ext_end {
        return SniParseResult::NotTls;
    }

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        let data_end = pos.saturating_add(ext_len);
        if data_end > ext_end {
            return SniParseResult::NotTls;
        }
        // Extension 0x0000 = server_name (SNI)
        if ext_type == 0x0000 {
            return parse_server_name_extension(&body[pos..data_end]);
        }
        pos = data_end;
    }

    SniParseResult::NoSni
}

fn parse_server_name_extension(ext: &[u8]) -> SniParseResult {
    if ext.len() < 2 {
        return SniParseResult::NoSni;
    }
    let list_len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
    let list_end = 2usize.saturating_add(list_len);
    if ext.len() < list_end {
        return SniParseResult::NoSni;
    }
    let mut pos = 2usize;
    while pos + 3 <= list_end {
        let name_type = ext[pos];
        let name_len = u16::from_be_bytes([ext[pos + 1], ext[pos + 2]]) as usize;
        pos += 3;
        let name_end = pos.saturating_add(name_len);
        if name_end > list_end {
            return SniParseResult::NoSni;
        }
        // 0x00 = host_name (DNS 域名)
        if name_type == 0x00 {
            if let Ok(host) = std::str::from_utf8(&ext[pos..name_end]) {
                let trimmed = host.trim();
                if !trimmed.is_empty() {
                    return SniParseResult::Found(trimmed.to_ascii_lowercase());
                }
            }
            return SniParseResult::NoSni;
        }
        pos = name_end;
    }
    SniParseResult::NoSni
}

#[cfg(test)]
pub(crate) fn build_test_client_hello(sni: Option<&str>) -> Vec<u8> {
    let mut exts = Vec::new();
    if let Some(host) = sni {
        let host_bytes = host.as_bytes();
        let entry_len = 1 + 2 + host_bytes.len();
        let ext_len = 2 + entry_len;
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&(ext_len as u16).to_be_bytes());
        exts.extend_from_slice(&(entry_len as u16).to_be_bytes());
        exts.push(0x00);
        exts.extend_from_slice(&(host_bytes.len() as u16).to_be_bytes());
        exts.extend_from_slice(host_bytes);
    }

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // TLS 1.2
    body.extend_from_slice(&[0xaa; 32]); // Random
    body.push(0); // Session ID len
    body.extend_from_slice(&2u16.to_be_bytes()); // Cipher suites len
    body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
    body.push(1); // Compression len
    body.push(0); // null compression
    if !exts.is_empty() {
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);
    }

    let mut hs = Vec::new();
    hs.push(0x01); // ClientHello
    let hs_len = body.len();
    hs.push(((hs_len >> 16) & 0xff) as u8);
    hs.push(((hs_len >> 8) & 0xff) as u8);
    hs.push((hs_len & 0xff) as u8);
    hs.extend_from_slice(&body);

    let mut record = Vec::new();
    record.push(0x16); // Handshake
    record.extend_from_slice(&[0x03, 0x01]); // TLS 1.0 record version
    record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    record.extend_from_slice(&hs);
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_sni_handles_valid_truncated_plaintext_and_missing_sni() {
        let hello = build_test_client_hello(Some("API.Example.COM"));
        assert_eq!(
            extract_sni_from_client_hello(&hello),
            SniParseResult::Found("api.example.com".to_string())
        );

        // 截断分片返回 Incomplete
        assert_eq!(
            extract_sni_from_client_hello(&hello[..10]),
            SniParseResult::Incomplete
        );

        // 明文 HTTP 返回 NotTls
        assert_eq!(
            extract_sni_from_client_hello(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"),
            SniParseResult::NotTls
        );

        // 无 SNI 扩展返回 NoSni
        let no_sni = build_test_client_hello(None);
        assert_eq!(
            extract_sni_from_client_hello(&no_sni),
            SniParseResult::NoSni
        );
    }
}
