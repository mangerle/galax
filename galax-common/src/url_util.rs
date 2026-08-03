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
