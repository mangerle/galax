//! Host 断言预编译与 IPv6 / FQDN 尾点规范化。

use std::borrow::Cow;
use std::net::Ipv6Addr;

/// 编译期预规范化的 Host 匹配模式，避免每次请求重复执行 IPv6 解析与去尾点分配。
#[derive(Debug, Clone)]
pub(crate) enum CompiledHostPattern {
    /// 全局通配 `*`
    Any,
    /// 精确匹配（已去除方括号、尾点并完成 IPv6 规范化）
    Exact(String),
    /// 单段前缀通配符（如 `*.example.com`）
    WildcardSuffix(String),
}

impl CompiledHostPattern {
    pub(crate) fn compile(raw: &str) -> Self {
        let normalized = normalize_host_literal(raw);
        let p = normalized.as_ref();
        if p == "*" {
            Self::Any
        } else if p.starts_with("*.") {
            Self::WildcardSuffix(p.to_ascii_lowercase())
        } else {
            Self::Exact(p.to_ascii_lowercase())
        }
    }

    #[inline]
    pub(crate) fn matches_normalized(&self, normalized_host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(pat) => pat.eq_ignore_ascii_case(normalized_host),
            Self::WildcardSuffix(pat) => galax_model::matches_wildcard_suffix(pat, normalized_host),
        }
    }
}

/// 将请求侧原始 Host Header 规范化为统一比较形式（剥离端口、去尾点、去方括号并规范化 IPv6）。
pub(crate) fn normalize_host(raw_host: &str) -> Cow<'_, str> {
    normalize_host_literal(clean_host_port(raw_host))
}

/// 对不含端口的 Host 字面量执行统一规范化（去 IPv6 方括号、去尾点并规范化 IPv6 文本）。
fn normalize_host_literal(host: &str) -> Cow<'_, str> {
    let host = strip_ipv6_brackets(host);
    let host = trim_trailing_dot(host);
    canonicalize_ipv6(host)
}

/// 清洗 Host 头部，剥离可能存在的端口号，支持 IPv4、IPv6 及标准域名。
fn clean_host_port(host: &str) -> &str {
    let trimmed = host.trim();
    if trimmed.starts_with('[') {
        // IPv6 地址如 "[::1]:8080" 或 "[2001:db8::1]"
        if let Some(end_bracket) = trimmed.rfind(']') {
            return &trimmed[..=end_bracket];
        }
    }
    // 未括 IPv6 字面量(如 "2001:db8::1"):不含 ':' 的普通域名/IPv4 直接跳过 IPv6 解析。
    if trimmed.contains(':') && trimmed.parse::<Ipv6Addr>().is_ok() {
        return trimmed;
    }
    // 域名或 IPv4 如 "api.example.com:8080" 或 "127.0.0.1:8080"
    match trimmed.split_once(':') {
        Some((domain, _port)) => domain,
        None => trimmed,
    }
}

/// 剥离 IPv6 地址的方括号(如有)。Host 头的 authority 形式恒带方括号
/// (`[::1]:8080`),配置则可能写成 `::1` 或 `[::1]`——两侧统一剥离后比较,
/// 两种写法等价。
///
/// 仅当括号内是**合法 IPv6 地址**时才剥离:非 IPv6 的方括号输入(如配置笔误
/// `[example.com]`)保持原样,避免把「原本永不匹配」的无效配置静默变为
/// 「匹配 example.com」的语义变化(纯增匹配原则:只放宽 `::1` ↔ `[::1]`
/// 两种 IPv6 写法,不改变任何既有匹配行为)。
fn strip_ipv6_brackets(s: &str) -> &str {
    if let Some(inner) = s.strip_prefix('[')
        && let Some(inner) = inner.strip_suffix(']')
        && inner.parse::<Ipv6Addr>().is_ok()
    {
        return inner;
    }
    s
}

/// 剥离 DNS FQDN 结尾点(若存在且剥离后非空),用于匹配前的归一化比较。
/// 裸 `.` 或空串保持原样,避免把无效输入变成匹配空主机。
fn trim_trailing_dot(s: &str) -> &str {
    match s.strip_suffix('.') {
        Some(stripped) if !stripped.is_empty() => stripped,
        _ => s,
    }
}

/// IPv6 文本规范化:可解析为 IPv6 地址时返回规范化后的字符串形式
/// (`::1` 与 `0:0:0:0:0:0:0:1` 是同一地址、文本不同,归一为同一形式后比较),
/// 否则原样借用返回。仅当两侧都可解析为 IPv6 时才可能触发规范化比较,
/// 对非 IPv6 输入零行为变化(纯增匹配)。
fn canonicalize_ipv6(s: &str) -> Cow<'_, str> {
    if !s.contains(':') {
        return Cow::Borrowed(s);
    }
    match s.parse::<Ipv6Addr>() {
        Ok(addr) => Cow::Owned(addr.to_string()),
        Err(_) => Cow::Borrowed(s),
    }
}

/// 匹配域名，支持全局通配 `*`、精确匹配与 `*.example.com` 前缀通配符匹配（仅测试辅助复用）。
#[cfg(test)]
fn match_host(pattern: &str, host: &str) -> bool {
    let compiled = CompiledHostPattern::compile(pattern);
    let normalized = normalize_host(host);
    compiled.matches_normalized(normalized.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_host_port() {
        assert_eq!(clean_host_port("api.example.com:8080"), "api.example.com");
        assert_eq!(clean_host_port("api.example.com"), "api.example.com");
        assert_eq!(clean_host_port("[::1]:8080"), "[::1]");
        assert_eq!(clean_host_port("[2001:db8::1]"), "[2001:db8::1]");
    }

    /// 回归:未括 IPv6 字面量不得被冒号切分截断成首段
    /// (旧实现把 "2001:db8::1:8080" 切成 "2001",与 host 谓词静默失配)。
    #[test]
    fn test_clean_host_port_unbracketed_ipv6() {
        assert_eq!(clean_host_port("2001:db8::1"), "2001:db8::1");
        assert_eq!(clean_host_port("2001:db8::1:8080"), "2001:db8::1:8080");
        assert_eq!(clean_host_port("api.example.com:8080"), "api.example.com");
        assert_eq!(clean_host_port("127.0.0.1:8080"), "127.0.0.1");
    }

    #[test]
    fn test_match_host_wildcards() {
        assert!(match_host("*", "api.example.com"));
        assert!(match_host("*", "anything"));
        assert!(match_host("api.example.com", "API.EXAMPLE.COM"));
        assert!(match_host("*.example.com", "sub.example.com"));
        assert!(!match_host("*.example.com", "notexample.com"));
        assert!(!match_host("*.example.com", "example.com"));
        assert!(!match_host("*.example.com", "a.b.example.com"));
        assert!(match_host("*.sub.example.com", "api.sub.example.com"));
    }

    /// 回归:IPv6 host 谓词两种写法(带/不带方括号)必须等价。
    #[test]
    fn test_match_host_ipv6_bracket_normalization() {
        assert!(match_host("[::1]", "[::1]"));
        assert!(match_host("::1", "[::1]"));
        assert!(match_host("[::1]", "::1"));
        assert!(match_host("::1", "::1"));
        assert!(match_host("::1", clean_host_port("[::1]:8080")));
        assert!(match_host("[2001:DB8::1]", "[2001:db8::1]"));
        assert!(!match_host("[example.com]", "example.com"));
        assert!(match_host("example.com", "example.com"));
    }
}
