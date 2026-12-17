//! URL 工具函数:percent-decode 与 hex 解码。
//!
//! 此前在 `crates/galax-router/src/registry.rs`、`crates/galax-plugin/src/impls/jwt.rs`、
//! `crates/galax-plugin/src/impls/api_signature.rs` 中各有一份相同实现,
//! 统一抽取到 `galax-model` 供所有 crate 复用。

use std::borrow::Cow;

/// 编码路径安全检测的最大解码轮数。
///
/// 正常请求不会出现多层 Percent-Encoding；超过该轮数仍持续变化时按异常输入拒绝，
/// 防止攻击者通过无限嵌套编码消耗 CPU，也避免把无法确定语义的路径交给上游。
const MAX_ENCODED_PATH_DECODE_ROUNDS: usize = 10;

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
    percent_decode_impl(value, true)
}

/// 仅解码 `%XX`，保留字面 `+`，用于路径、Header 等非 form 编码上下文。
pub fn percent_decode_preserving_plus(value: &str) -> String {
    percent_decode_impl(value, false)
}

/// 仅解码 `%XX` 的借用优先版本：路径不含可解码 `%XX` 时零分配返回 `Cow::Borrowed`。
///
/// 用于请求路径热路径，避免常规干净 URL 也构造一份重复的路径字符串。
pub fn percent_decode_preserving_plus_cow(value: &str) -> Cow<'_, str> {
    if !value.contains('%') {
        return Cow::Borrowed(value);
    }
    let mut out = Vec::new();
    if !percent_decode_bytes_into(value.as_bytes(), false, &mut out) {
        return Cow::Borrowed(value);
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// 判断路径是否包含编码后的路径穿越或分隔符绕过。
///
/// 该函数用于路由边界的安全拒绝，不参与生成实际转发路径。它会有限轮次地解码
/// Percent-Encoding，并检测两类危险语义：
/// - 任意轮次出现 `%2f` 或 `%5c`，即编码斜杠或反斜杠；
/// - 解码后出现 `.` 或 `..` 路径段，即编码点段。
///
/// 采用 fail-closed 策略：多层编码在轮数上限内仍继续变化时视为危险输入。
pub fn contains_encoded_path_traversal(path: &str) -> bool {
    if !path.contains('%') {
        return false;
    }

    let mut current = Cow::Borrowed(path);
    for _ in 0..MAX_ENCODED_PATH_DECODE_ROUNDS {
        if contains_encoded_separator(current.as_ref()) {
            return true;
        }

        let decoded = percent_decode_preserving_plus(current.as_ref());
        if decoded == current.as_ref() {
            return false;
        }
        if decoded
            .split(['/', '\\'])
            .any(|segment| matches!(segment, "." | ".."))
        {
            return true;
        }
        current = Cow::Owned(decoded);
    }

    true
}

/// 检测当前字符串中是否包含编码斜杠或反斜杠。
fn contains_encoded_separator(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.windows(3).any(|window| {
        window[0] == b'%'
            && window[1].eq_ignore_ascii_case(&b'2')
            && window[2].eq_ignore_ascii_case(&b'f')
            || window[0] == b'%'
                && window[1].eq_ignore_ascii_case(&b'5')
                && window[2].eq_ignore_ascii_case(&b'c')
    })
}

/// 将字节序列执行一轮 URL 解码并写入复用缓冲 `out`，返回是否发生真实解码变更。
///
/// # 设计原理（Why）
/// 上层安全插件（如 `WafLite`）对多轮编码进行检测时，绝大多数输入只包含普通字面字符
/// 或伪 `%`（如 `"50%"`）。本函数先快速扫描首个真实可解码偏移（`+` 或合法 `%XX`），
/// 无变化时零拷贝返回 `false`；发生解码时直接在调用方传入的 `out` 缓冲中复用内存，
/// 同时保留原始字节语义（不强制 UTF-8 `lossy` 替换），避免攻击者利用畸形字节绕过检测。
pub fn percent_decode_bytes_into(bytes: &[u8], decode_plus: bool, out: &mut Vec<u8>) -> bool {
    let mut i = 0;
    let first_change = loop {
        if i >= bytes.len() {
            return false;
        }
        match bytes[i] {
            b'+' if decode_plus => break i,
            b'%' if i + 2 < bytes.len()
                && hex_val(bytes[i + 1]).is_some()
                && hex_val(bytes[i + 2]).is_some() =>
            {
                break i;
            }
            _ => i += 1,
        }
    };

    out.clear();
    out.reserve(bytes.len());
    out.extend_from_slice(&bytes[..first_change]);

    let mut plain_start = first_change;
    i = first_change;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if decode_plus => {
                if plain_start < i {
                    out.extend_from_slice(&bytes[plain_start..i]);
                }
                out.push(b' ');
                i += 1;
                plain_start = i;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    if plain_start < i {
                        out.extend_from_slice(&bytes[plain_start..i]);
                    }
                    out.push((h << 4) | l);
                    i += 3;
                    plain_start = i;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    if plain_start < bytes.len() {
        out.extend_from_slice(&bytes[plain_start..]);
    }
    true
}

fn percent_decode_impl(value: &str, decode_plus: bool) -> String {
    let mut out = Vec::new();
    if !percent_decode_bytes_into(value.as_bytes(), decode_plus, &mut out) {
        return value.to_string();
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 判断路径是否可能包含需要规范化的片段（空串、相对点段、连续斜杠）。
///
/// 99.9%+ 的常规干净路径（如 `/api/v1/users`）直接返回 `false`，使 [`normalize_path`]
/// 得以零堆分配借用返回。
#[inline]
fn needs_normalization(path: &str) -> bool {
    path.is_empty() || path == "." || path == ".." || path.contains("//") || path.contains("/.")
}

/// 单次字节扫描快速判定路径是否既无需规范化也不含 Percent-Encoding。
///
/// # 设计原理（Why）
/// 99.9%+ 的常规请求路径（如 `/api/v1/users`）既不含 `//`、`/.` 等相对段，也不含 `%`。
/// 此前数据面每请求需分别扫描 `needs_normalization`（含多次子串检索）与 `contains('%')`，
/// 合并为单次线性扫描后，干净路径可直接零分配跳过后续规范化与解码检查。
#[inline]
pub fn is_clean_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() || path == "." || path == ".." {
        return false;
    }
    let mut prev = 0u8;
    for &b in bytes {
        if b == b'%' {
            return false;
        }
        if prev == b'/' && (b == b'/' || b == b'.') {
            return false;
        }
        prev = b;
    }
    true
}

/// 遵循 RFC 3986 Section 5.2.4 的路径规范化算法：
/// 1. 消除点段：`/./` 变为 `/`，`/../` 弹出上一级目录；
/// 2. 合并连续多个斜杠 `//` 为单个斜杠 `/`；
/// 3. 保留前导与尾随斜杠特征，以 `/.` 或 `/..` 结尾时保留尾随斜杠，防止路径遍历攻击绕过鉴权。
///
/// **设计考量与边界说明**：
/// - 本函数严格操作字面 URI 路径分段，**不对 `%2e` (`.`) 或 `%2f` (`/`) 进行隐式 Percent-Decoding**；
/// - 这保证了网关在路由匹配与向上游透传路径时语义完全一致，避免因提前解码导致代理请求与客户端原始请求失真；
/// - 针对包含 `%2e%2e` 等多重编码的攻击行为，由上层安全插件（如 `WafLite`）进行递归解码安全扫描。
pub fn normalize_path(path: &str) -> Cow<'_, str> {
    if path.is_empty() {
        return Cow::Borrowed("/");
    }
    if !needs_normalization(path) {
        return Cow::Borrowed(path);
    }

    let is_absolute = path.starts_with('/');
    // 检查末尾是否需要保留斜杠（包括原始以 / 结尾，或者以 /. 或 /.. 结尾 RFC 3986 5.2.4）
    let has_trailing_slash = path.ends_with('/')
        || path.ends_with("/.")
        || path == "."
        || path.ends_with("/..")
        || path == "..";

    let mut segments = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {
                // 忽略空段（由连续斜杠引起）和当前目录 "."
            }
            ".." => {
                // 弹出上一级目录，但不会越过根路径
                segments.pop();
            }
            _ => {
                segments.push(seg);
            }
        }
    }

    let mut result = String::with_capacity(path.len() + 1);
    if is_absolute {
        result.push('/');
    }

    // 逐段追加，避免 segments.join("/") 产生多余的中间 String 堆分配 (问题 21)
    for (i, seg) in segments.iter().enumerate() {
        if i > 0 {
            result.push('/');
        }
        result.push_str(seg);
    }

    if has_trailing_slash && !result.ends_with('/') {
        result.push('/');
    }

    if result.is_empty() {
        if is_absolute {
            Cow::Borrowed("/")
        } else {
            Cow::Borrowed(".")
        }
    } else {
        Cow::Owned(result)
    }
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
        assert_eq!(percent_decode_preserving_plus("a+b%20c"), "a+b c");
        assert_eq!(percent_decode("%E4%BD%A0%E5%A5%BD"), "你好");
        assert_eq!(percent_decode("a%20b"), "a b");
        // 非法 % 序列保留原字符
        assert_eq!(percent_decode("a%zz"), "a%zz");
        assert_eq!(percent_decode("100%"), "100%");
        assert!(matches!(
            percent_decode_preserving_plus_cow("/plain/path"),
            Cow::Borrowed("/plain/path")
        ));
        assert_eq!(
            percent_decode_preserving_plus_cow("/a%20b").as_ref(),
            "/a b"
        );

        let mut buf = Vec::new();
        assert!(!percent_decode_bytes_into(
            b"rate=100%+ok%zz",
            false,
            &mut buf
        ));
        assert!(buf.is_empty());
        assert!(percent_decode_bytes_into(b"a+b%3C%ff", true, &mut buf));
        assert_eq!(buf, b"a b<\xff");
    }

    #[test]
    fn test_contains_encoded_path_traversal() {
        for path in [
            "/api/%2e%2e/admin",
            "/api/%2E%2E/admin",
            "/api/%2e/admin",
            "/api/%252e%252e/admin",
            "/api/a%2fb",
            "/api/a%5Cb",
            "/api/%25252e%25252e/admin",
        ] {
            assert!(contains_encoded_path_traversal(path), "应拒绝 {path}");
        }

        for path in [
            "/api/v1/users",
            "/api/file%2Etxt",
            "/api/%20space",
            "/api/value%2Dwith-dash",
        ] {
            assert!(!contains_encoded_path_traversal(path), "不应误拒 {path}");
        }
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("/a/b/c"), "/a/b/c");
        assert!(matches!(normalize_path("/a/b/c"), Cow::Borrowed(_)));
        assert!(matches!(normalize_path("/"), Cow::Borrowed(_)));
        assert_eq!(normalize_path("/a/./b/./c"), "/a/b/c");
        assert_eq!(normalize_path("/a/../b/c"), "/b/c");
        assert_eq!(normalize_path("/a/b/../../c"), "/c");
        assert_eq!(normalize_path("/../../../c"), "/c");
        assert_eq!(normalize_path("/public/../admin/delete"), "/admin/delete");
        assert_eq!(normalize_path("//public///admin//"), "/public/admin/");
        assert_eq!(normalize_path("/a/b/"), "/a/b/");
        assert_eq!(normalize_path("a/b/c"), "a/b/c");
        // 边界测试 (RFC 3986 5.2.4)
        assert_eq!(normalize_path("/a/b/."), "/a/b/");
        assert_eq!(normalize_path("/a/b/c/.."), "/a/b/");
        assert_eq!(normalize_path("/."), "/");
        assert_eq!(normalize_path("/.."), "/");
        assert_eq!(normalize_path("//"), "/");
        assert_eq!(normalize_path("///"), "/");
    }

    #[test]
    fn test_is_clean_path() {
        for clean in [
            "/",
            "/api/v1/users",
            "/healthz",
            "/static/app.js",
            "a/b.txt",
        ] {
            assert!(is_clean_path(clean), "应判定为干净路径: {clean}");
        }
        for dirty in [
            "",
            ".",
            "..",
            "/a//b",
            "/a/./b",
            "/a/../b",
            "/.",
            "/..",
            "/api/%2e%2e",
            "/api/file%20name",
        ] {
            assert!(!is_clean_path(dirty), "应进入规范化或解码检查: {dirty}");
        }
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn normalize_path_is_idempotent_and_removes_ambiguous_segments(
            segments in prop::collection::vec(prop::sample::select(vec!["a", "b", "c", ".", "..", ""]), 0..12)
        ) {
            let input = format!("/{}", segments.join("/"));
            let normalized = normalize_path(&input).into_owned();
            prop_assert!(!normalized.contains("//"));
            prop_assert!(normalized.split('/').all(|segment| !matches!(segment, "." | "..")));
            prop_assert_eq!(&normalize_path(&normalized).into_owned(), &normalized);
        }
    }
}
