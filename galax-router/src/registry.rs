use crate::route::Route;
use galax_common::RouteDefinition;
use matchit::Router as MatchitRouter;
use std::collections::HashMap;
use std::sync::Arc;

/// 路由注册中心（匹配引擎），用于高效检索匹配的路由。
/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

pub struct RouteRegistry {
    // 运行时路由为不可变配置，以 Arc 共享避免每请求深拷贝 predicates/plugins 等字段。
    routes: HashMap<String, Arc<Route>>,
    /// 基于 matchit 的路由检索树，值存储的是路由 ID
    router: MatchitRouter<String>,
}

impl RouteRegistry {
    /// 根据一组路由定义构建注册中心。
    pub fn new(definitions: Vec<RouteDefinition>) -> anyhow::Result<Self> {
        let mut routes = HashMap::new();
        let mut router = MatchitRouter::new();

        for def in definitions {
            let route_id = def.id.clone();
            let route: Route = def.into();

            // 寻找路由中的 Path 断言并注册到 matchit 树中。
            // 多条 Path 之间为 OR:每条模式都注册,命中任一即匹配该路由。
            let mut path_registered = false;
            if let Some(paths) = &route.predicates.path {
                for path_pattern in paths {
                    // matchit 要求的路径格式必须以 '/' 开头。
                    let formatted_pattern = format_matchit_path(path_pattern);
                    log::info!(
                        "正在向路由匹配树注册路径: {} -> 路由 ID: {}",
                        formatted_pattern,
                        route_id
                    );
                    router.insert(formatted_pattern, route_id.clone())?;
                    path_registered = true;
                }
            }

            // 路由必须配置 path 断言,否则构建阶段直接报错,不做静默兜底。
            if !path_registered {
                anyhow::bail!(
                    "路由 [{}] 未配置 path 断言——至少需要指定一条路径模式",
                    route_id
                );
            }

            routes.insert(route_id, Arc::new(route));
        }

        Ok(Self { routes, router })
    }

    /// 匹配请求。
    ///
    /// # 性能设计说明
    /// 为了避免在高并发环境下每次请求路由匹配时都去遍历与克隆整个 HTTP 头部并构建 HashMap，
    /// 本函数采用闭包（get_header）的形式实现【零拷贝与按需延迟获取】。
    /// 只有在当前候选路由明确配置了 Header 断言时，才会触发闭包去提取特定的请求头，从而消除了绝大多数普通路由和 404 场景下的无谓堆分配。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        mut get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        // 1. 首选在 matchit 树中进行路径检索
        let matched = self.router.at(path).ok()?;
        let route_id = matched.value;
        let route = self.routes.get(route_id)?;

        // 2. 二次过滤:Method(多条 OR,命中任一即通过)与 Header(多键值 AND,全部满足)。
        //    Path 已在第一步通过 matchit 校验,此处不再检查。

        // Method:多条之间 OR,大小写不敏感;未配置则不约束。
        if let Some(methods) = &route.predicates.method {
            if !methods.iter().any(|m| m.eq_ignore_ascii_case(method)) {
                log::debug!(
                    "路由 {} 方法断言不匹配: 期望任一 {:?}, 实际 {}",
                    route_id,
                    methods,
                    method
                );
                return None;
            }
        }

        // Header:多个键值对之间 AND,每个头按其匹配规则(exact/prefix/regex)校验。
        if let Some(headers) = &route.predicates.header {
            for (name, matcher) in headers {
                if !get_header(name).is_some_and(|a| matcher.matches(a)) {
                    log::debug!(
                        "路由 {} 请求头断言不匹配: 键 {}, 匹配规则 {:?}",
                        route_id,
                        name,
                        matcher
                    );
                    return None;
                }
            }
        }

        // Host: 多条之间为 OR，支持精确和通配符域名，未配置则不约束。
        if let Some(hosts) = &route.predicates.host {
            let actual_host = get_header("Host").map(|h| {
                // 有时 host 包含端口，例如 api.example.com:8000，需要清洗
                match h.split_once(':') {
                    Some((domain, _port)) => domain,
                    None => h,
                }
            });

            let is_matched = match actual_host {
                Some(actual) => hosts.iter().any(|h| match_host(h, actual)),
                None => false,
            };

            if !is_matched {
                log::debug!(
                    "路由 {} 域名断言不匹配: 期望任一 {:?}, 实际 {:?}",
                    route_id,
                    hosts,
                    actual_host
                );
                return None;
            }
        }

        // 提取 matchit 的路径参数，存入 params（优化为零哈希开销的紧凑 Vec 存储，移至此处延迟分配）
        let mut params = Vec::with_capacity(matched.params.len());
        for (k, v) in matched.params.iter() {
            params.push((k.to_string(), v.to_string()));
        }

        Some((route, params))
    }

    /// 获取所有的路由列表。
    pub fn routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }
}

/// 格式化路径，使之与 matchit 兼容。
/// 例如把 "/api/**" 转换为 "/api/{*path}"
fn format_matchit_path(pattern: &str) -> String {
    let mut p = pattern.to_string();
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    // 替换通配符为 matchit 的 {*path} 语法
    for suffix in &["/**", "/*"] {
        if p.ends_with(suffix) {
            p.truncate(p.len() - suffix.len());
            if !p.ends_with('/') {
                p.push('/');
            }
            p.push_str("{*path}");
            break;
        }
    }
    p
}

/// 匹配域名，支持精确匹配与 *.example.com 通配符匹配。
///
/// 大小写不敏感(DNS 域名规范);通配符 `*.example.com` 仅匹配 `<sub>.example.com`
/// (点号边界,防 `notexample.com` 误命中),不匹配 apex `example.com` 本身。
fn match_host(pattern: &str, host: &str) -> bool {
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }

    if let Some(suffix) = pattern.strip_prefix("*.") {
        let n = suffix.len();
        // host.len() > n:排除 apex(长度相等);点号边界:防 notexample.com 误命中
        return host.len() > n
            && host.as_bytes()[host.len() - n..].eq_ignore_ascii_case(suffix.as_bytes())
            && host.as_bytes()[host.len() - n - 1] == b'.';
    }

    false
}

#[cfg(test)]
mod tests {
    use super::match_host;

    #[test]
    fn exact_match_case_insensitive() {
        assert!(match_host("api.example.com", "api.example.com"));
        assert!(match_host("api.example.com", "API.Example.COM"));
        assert!(!match_host("api.example.com", "api.other.com"));
    }

    #[test]
    fn wildcard_matches_subdomain() {
        assert!(match_host("*.example.com", "a.example.com"));
        assert!(match_host("*.example.com", "sub.a.example.com"));
        assert!(match_host("*.example.com", "A.Example.com"));
    }

    #[test]
    fn wildcard_rejects_lookalike_without_dot_boundary() {
        // 点号边界:notexample.com 不是 example.com 的子域
        assert!(!match_host("*.example.com", "notexample.com"));
        assert!(!match_host("*.example.com", "evilexample.com"));
    }

    #[test]
    fn wildcard_rejects_apex() {
        // *.example.com 不匹配 example.com 本身
        assert!(!match_host("*.example.com", "example.com"));
    }
}
