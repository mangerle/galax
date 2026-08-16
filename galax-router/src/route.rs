use galax_common::{PluginDefinition, Predicates, RouteDefinition, TimeoutConfig, UpstreamTarget};
use std::borrow::Cow;
use std::net::Ipv6Addr;

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: String,
    pub uri: String,
    pub order: i32,
    pub predicates: Predicates,
    pub plugins: Vec<PluginDefinition>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
    pub timeout: Option<TimeoutConfig>,
    pub target: UpstreamTarget,
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        let target = UpstreamTarget::parse(&def.uri);
        // 配置态断言即运行态:正则在反序列化时已由 RegexSpec 预编译,
        // 路由构建无需额外编译阶段,也不可失败。
        Route {
            id: def.id,
            uri: def.uri,
            order: def.order,
            predicates: def.predicates,
            plugins: def.plugins,
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
            timeout: def.timeout,
            target,
        }
    }
}

impl Route {
    /// 评估当前路由的所有断言谓词是否全部匹配 (AND 关系)
    pub fn matches_predicates<'a, FH, FQ>(
        &self,
        method: &str,
        mut get_headers: FH,
        mut get_query_param: FQ,
    ) -> bool
    where
        FH: FnMut(&str, &mut dyn FnMut(&'a str) -> bool),
        // Query 值需要 URL 解码(+ -> 空格, %xx -> 字节),返回 owned String
        FQ: FnMut(&str) -> Option<String>,
    {
        // 1. Method 断言校验 (多条 OR，大小写不敏感)
        if let Some(methods) = &self.predicates.method {
            if !methods.iter().any(|m| m.eq_ignore_ascii_case(method)) {
                return false;
            }
        }

        // 2. Header 断言校验 (多键值对 AND，单键多值 OR)
        if let Some(headers) = &self.predicates.header {
            for (name, matcher) in headers {
                let mut matched = false;
                get_headers(name, &mut |val| {
                    if matcher.matches(val) {
                        matched = true;
                        return false;
                    }
                    true
                });
                if !matched {
                    return false;
                }
            }
        }

        // 3. Host 断言校验 (多条 OR)
        if let Some(hosts) = &self.predicates.host {
            let mut matched = false;
            get_headers("Host", &mut |raw_host| {
                let actual = clean_host_port(raw_host);
                if hosts.iter().any(|h| match_host(h, actual)) {
                    matched = true;
                    return false;
                }
                true
            });

            if !matched {
                return false;
            }
        }

        // 4. Query 断言校验 (多键值对 AND)
        if let Some(queries) = &self.predicates.query {
            for (name, matcher) in queries {
                if !get_query_param(name).is_some_and(|a| matcher.matches(&a)) {
                    return false;
                }
            }
        }

        true
    }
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
    // 未括 IPv6 字面量(如 "2001:db8::1" 或 "2001:db8::1:8080"——末段 8080
    // 是合法 16 位组):先按完整地址解析,成功则整体返回。旧实现冒号切分
    // 会把 IPv6 截断成首段("2001"),与 host 谓词静默失配。
    if trimmed.parse::<Ipv6Addr>().is_ok() {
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
    if let Some(inner) = s.strip_prefix('[') {
        if let Some(inner) = inner.strip_suffix(']') {
            if inner.parse::<Ipv6Addr>().is_ok() {
                return inner;
            }
        }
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
fn canonicalize_ipv6<'a>(s: &'a str) -> Cow<'a, str> {
    match s.parse::<Ipv6Addr>() {
        Ok(addr) => Cow::Owned(addr.to_string()),
        Err(_) => Cow::Borrowed(s),
    }
}

/// 匹配域名，支持全局通配 `*`、精确匹配与 `*.example.com` 前缀通配符匹配。
fn match_host(pattern: &str, host: &str) -> bool {
    // 方括号归一化:clean_host_port 返回的 IPv6 authority 形式带括号(`[::1]`),
    // 配置写 `::1` 或 `[::1]` 都应命中(纯增匹配,不会移除既有 `[::1]` 配置的匹配)。
    let pattern = strip_ipv6_brackets(pattern);
    let host = strip_ipv6_brackets(host);

    // FQDN 尾点归一化:DNS 权威形式域名可带结尾点(`api.example.com.` 与
    // `api.example.com` 等价,常见于 DNS LB / absolute-form URI 的 Host 头)。
    // 两侧同时剥尾点后比较(纯增匹配:只放宽两种等价写法,不改既有匹配)。
    let pattern = trim_trailing_dot(pattern);
    let host = trim_trailing_dot(host);

    // IPv6 规范化:相等性按「解析后的地址」而非文本形式判断——`::1` 与
    // `0:0:0:0:0:0:0:1` 是同一地址、文本不同,文本比较会静默失配(纯增匹配)。
    let pattern = canonicalize_ipv6(pattern);
    let host = canonicalize_ipv6(host);

    // 1. 全局通配符 '*' 匹配任意 Host
    if pattern == "*" {
        return true;
    }

    // 2. 精确匹配 (大小写不敏感)
    if pattern.eq_ignore_ascii_case(&host) {
        return true;
    }

    // 3. '*.example.com' 前缀通配符匹配
    galax_common::matches_wildcard_suffix(&pattern, &host)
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
        // 域名/带端口域名不受影响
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
        // 单 label 语义:*.example.com 不匹配多级子域
        assert!(!match_host("*.example.com", "a.b.example.com"));
        assert!(match_host("*.sub.example.com", "api.sub.example.com"));
    }

    /// 回归:IPv6 host 谓词两种写法(带/不带方括号)必须等价。
    /// clean_host_port 返回带括号的 authority 形式(`[::1]`),配置写 `::1` 时
    /// 旧实现两侧字符串不等、恒不匹配,IPv6 服务 host 谓词静默失效。
    #[test]
    fn test_match_host_ipv6_bracket_normalization() {
        // 配置带括号、实际带括号(clean_host_port 产出形态)
        assert!(match_host("[::1]", "[::1]"));
        // 配置不带括号、实际带括号(旧实现不匹配)
        assert!(match_host("::1", "[::1]"));
        // 配置带括号、实际不带括号
        assert!(match_host("[::1]", "::1"));
        // 两端都不带括号
        assert!(match_host("::1", "::1"));
        // IPv6 带端口经 clean_host_port 剥端口后仍为 [::1],命中
        assert!(match_host("::1", clean_host_port("[::1]:8080")));
        // 大小写不敏感仍生效
        assert!(match_host("[2001:DB8::1]", "[2001:db8::1]"));
        // 方括号不作为普通域名的字面量:非括号形态的 [] 不得被误剥
        assert!(!match_host("[example.com]", "example.com"));
        assert!(match_host("example.com", "example.com"));
    }
}
