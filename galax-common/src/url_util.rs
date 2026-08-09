//! URL 工具函数:percent-decode 与 hex 解码。
//!
//! 此前在 `galax-router/src/registry.rs`、`galax-plugin/src/impls/jwt.rs`、
//! `galax-plugin/src/impls/api_signature.rs` 中各有一份相同实现,
//! 统一抽取到 `galax-common` 供所有 crate 复用。

/// 将单个 ASCII hex 字符解码为 nibble（0–15）。
/// 大小写均支持，非法字符返回 None。
#[inline]
pub fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 字节序列的十六进制编码(小写,每字节两个字符)。
///
/// 单次预分配输出缓冲后逐字节 push,替代逐字节 `format!("{b:02x}")` 的
/// N 次独立堆分配(如 32 字节 SHA-256 摘要此前产生 32 次分配)。
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// URL 解码:`+` 转空格、`%xx` 转字节(UTF-8 非法时按字节 lossy 解码)。
///
/// 用于 query 参数值与参数名的 percent-decode,使 `Exact("a b")` 能匹配
/// `?x=a+b`，`Exact("你好")` 能匹配 `?x=%E4%BD%A0%E5%A5%BD`。
pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push(h << 4 | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_val() {
        assert_eq!(hex_val(b'0'), Some(0));
        assert_eq!(hex_val(b'9'), Some(9));
        assert_eq!(hex_val(b'a'), Some(10));
        assert_eq!(hex_val(b'f'), Some(15));
        assert_eq!(hex_val(b'A'), Some(10));
        assert_eq!(hex_val(b'F'), Some(15));
        assert_eq!(hex_val(b'g'), None);
        assert_eq!(hex_val(b' '), None);
    }

    #[test]
    fn test_bytes_to_hex() {
        // 空输入 -> 空串
        assert_eq!(bytes_to_hex(&[]), "");
        // 全 0x00 与全 0xff
        assert_eq!(bytes_to_hex(&[0x00, 0x00]), "0000");
        assert_eq!(bytes_to_hex(&[0xff, 0xff]), "ffff");
        // 小写输出 + 与逐字节 format! 等价(回归:旧实现逐字节 format 的语义)
        let digest: Vec<u8> = (0u8..32).collect();
        let expected: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(bytes_to_hex(&digest), expected);
        // hex_val 与 bytes_to_hex 互逆(编码后解码还原)
        for &b in &digest {
            let hi = hex_val(bytes_to_hex(&[b]).as_bytes()[0]).unwrap();
            let lo = hex_val(bytes_to_hex(&[b]).as_bytes()[1]).unwrap();
            assert_eq!((hi << 4) | lo, b);
        }
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%E4%BD%A0%E5%A5%BD"), "你好");
        assert_eq!(percent_decode("a%20b"), "a b");
        // 非法 % 序列保留原字符
        assert_eq!(percent_decode("a%zz"), "a%zz");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
