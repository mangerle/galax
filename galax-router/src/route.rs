use galax_common::{PluginDefinition, Predicates, RouteDefinition, TimeoutConfig, UpstreamTarget};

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
        mut get_header: FH,
        mut get_query_param: FQ,
    ) -> bool
    where
        FH: FnMut(&str) -> Option<&'a str>,
        // Query 值需要 URL 解码(+ -> 空格, %xx -> 字节),返回 owned String
        FQ: FnMut(&str) -> Option<String>,
    {
        // 1. Method 断言校验 (多条 OR，大小写不敏感)
        if let Some(methods) = &self.predicates.method {
            if !methods.iter().any(|m| m.eq_ignore_ascii_case(method)) {
                return false;
            }
        }

        // 2. Header 断言校验 (多键值对 AND)
        if let Some(headers) = &self.predicates.header {
            for (name, matcher) in headers {
                if !get_header(name).is_some_and(|a| matcher.matches(a)) {
                    return false;
                }
            }
        }

        // 3. Host 断言校验 (多条 OR)
        if let Some(hosts) = &self.predicates.host {
            let actual_host = get_header("Host").map(clean_host_port);

            let is_matched = match actual_host {
                Some(actual) => hosts.iter().any(|h| match_host(h, actual)),
                None => false,
            };

            if !is_matched {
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
    if trimmed.parse::<std::net::Ipv6Addr>().is_ok() {
        return trimmed;
    }
    // 域名或 IPv4 如 "api.example.com:8080" 或 "127.0.0.1:8080"
    match trimmed.split_once(':') {
        Some((domain, _port)) => domain,
        None => trimmed,
    }
}

/// 匹配域名，支持全局通配 `*`、精确匹配与 `*.example.com` 前缀通配符匹配。
fn match_host(pattern: &str, host: &str) -> bool {
    // 1. 全局通配符 '*' 匹配任意 Host
    if pattern == "*" {
        return true;
    }

    // 2. 精确匹配 (大小写不敏感)
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }

    // 3. '*.example.com' 前缀通配符匹配
    galax_common::matches_wildcard_suffix(pattern, host)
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
}
