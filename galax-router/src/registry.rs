use crate::route::Route;
use galax_common::RouteDefinition;
use matchit::Router as MatchitRouter;
use std::collections::HashMap;
use std::sync::Arc;

/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

/// 挂载在 Radix Tree 节点的候选路由链
#[derive(Clone, Debug)]
pub struct RouteChain {
    /// 候选路由列表，按 Order 升序 (数值越小越优先) 排序
    pub routes: Vec<Arc<Route>>,
}

pub struct RouteRegistry {
    // 运行时路由为不可变配置，以 Arc 共享避免每请求深拷贝 predicates/plugins 等字段。
    routes: HashMap<String, Arc<Route>>,
    /// 基于 matchit 的路由检索树，值存储的是候选路由链 RouteChain
    router: MatchitRouter<RouteChain>,
}

impl RouteRegistry {
    /// 根据一组路由定义构建注册中心。
    pub fn new(definitions: Vec<RouteDefinition>) -> anyhow::Result<Self> {
        let mut routes = HashMap::new();
        // 临时 HashMap: formatted_path -> Vec<Arc<Route>>
        let mut path_to_routes: HashMap<String, Vec<Arc<Route>>> = HashMap::new();

        for def in definitions {
            let route_id = def.id.clone();
            let route = Arc::new(Route::from(def));

            // 寻找路由中的 Path 断言并注册到 matchit 树中。
            // 多条 Path 之间为 OR:每条模式都注册,命中任一即匹配该路由。
            let mut path_registered = false;
            if let Some(paths) = &route.predicates.path {
                for path_pattern in paths {
                    // matchit 要求的路径格式必须以 '/' 开头。
                    let formatted_pattern = format_matchit_path(path_pattern);
                    log::info!(
                        "正在向路由匹配树注册路径: {} -> 路由 ID: {}, Order: {}",
                        formatted_pattern,
                        route_id,
                        route.order
                    );
                    path_to_routes
                        .entry(formatted_pattern)
                        .or_default()
                        .push(route.clone());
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

            routes.insert(route_id, route);
        }

        let mut router = MatchitRouter::new();
        for (path, mut chain_routes) in path_to_routes {
            // order 越小越优先匹配
            chain_routes.sort_by_key(|r| r.order);
            router.insert(
                path,
                RouteChain {
                    routes: chain_routes,
                },
            )?;
        }

        Ok(Self { routes, router })
    }

    /// 匹配请求。
    ///
    /// # 性能设计说明
    /// 为了避免在高并发环境下每次请求路由匹配时都去遍历与克隆整个 HTTP 头部并构建 HashMap，
    /// 本函数采用闭包（get_header）的形式实现【零拷贝与按需延迟获取】。
    /// 只有在当前候选路由明确配置了 Header 断言时，才会触发闭包去提取特定的请求头；
    /// 当配置了 Query 断言时，才会延迟零分配解析 query_str，从而消除了绝大多数普通路由和 404 场景下的无谓堆分配。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&'a str>,
        mut get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        // 1. 首选在 matchit 树中进行路径检索，获取候选路由链
        let matched = self.router.at(path).ok()?;
        let chain = matched.value;

        // 2. 按 order 顺序遍历候选路由链，短路校验断言
        for route in &chain.routes {
            let is_matched = route.matches_predicates(method, &mut get_header, |q_name| {
                query_str.and_then(|qs| parse_query_param(qs, q_name))
            });

            if is_matched {
                // 提取 matchit 的路径参数
                let mut params = Vec::with_capacity(matched.params.len());
                for (k, v) in matched.params.iter() {
                    params.push((k.to_string(), v.to_string()));
                }
                return Some((route, params));
            }
        }

        None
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

/// 从 query 字符串 (例如 "foo=bar&env=gray") 中延迟零分配匹配单个 key 的 value
fn parse_query_param<'q>(query_str: &'q str, target_name: &str) -> Option<&'q str> {
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if k == target_name {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{HeaderMatch, Predicates, RegexSpec};

    #[test]
    fn test_route_matching_with_order_and_predicates() {
        let mut def1 = RouteDefinition::new("user-service-prod", "lb://user-service");
        def1.order = 10;
        def1.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["GET".to_string()]),
            ..Default::default()
        };

        let mut def2 = RouteDefinition::new("user-service-gray", "lb://user-service-gray");
        def2.order = -10; // 数值越小越优先
        def2.predicates = Predicates {
            path: Some(vec!["/user/**".to_string()]),
            method: Some(vec!["GET".to_string()]),
            header: Some(HashMap::from([(
                "X-Env".to_string(),
                HeaderMatch::Exact("gray".to_string()),
            )])),
            query: Some(HashMap::from([(
                "version".to_string(),
                HeaderMatch::Exact("v2".to_string()),
            )])),
            ..Default::default()
        };

        let registry = RouteRegistry::new(vec![def1, def2]).unwrap();

        // 包含 X-Env=gray 与 version=v2 的请求，应该被 order: -10 的灰度路由命中
        let headers = HashMap::from([("X-Env".to_string(), "gray".to_string())]);
        let matched = registry.match_route(
            "/user/profile/info",
            "GET",
            Some("version=v2&debug=true"),
            |n| headers.get(n).map(|s| s.as_str()),
        );
        assert!(matched.is_some());
        let (route, _) = matched.unwrap();
        assert_eq!(route.id, "user-service-gray");

        // 不包含灰度 Header/Query 的请求，回退被 prod 路由命中
        let matched_prod = registry.match_route("/user/profile/info", "GET", None, |_| None);
        assert!(matched_prod.is_some());
        let (route_prod, _) = matched_prod.unwrap();
        assert_eq!(route_prod.id, "user-service-prod");
    }

    #[test]
    fn test_header_match_modes() {
        let mut def = RouteDefinition::new("header-test", "lb://svc");
        def.predicates = Predicates {
            path: Some(vec!["/api/**".to_string()]),
            method: None,
            header: Some(HashMap::from([
                ("X-Exact".to_string(), HeaderMatch::Exact("v1".to_string())),
                (
                    "X-Prefix".to_string(),
                    HeaderMatch::Prefix("Bearer ".to_string()),
                ),
                (
                    "X-Version".to_string(),
                    HeaderMatch::Regex(RegexSpec::new(r"^v\d+\.\d+$").unwrap()),
                ),
            ])),
            ..Default::default()
        };

        let registry = RouteRegistry::new(vec![def]).unwrap();

        let ok = |n: &str| -> Option<&'static str> {
            match n {
                "X-Exact" => Some("v1"),
                "X-Prefix" => Some("Bearer abc123"),
                "X-Version" => Some("v2.3"),
                _ => None,
            }
        };

        let matched = registry.match_route("/api/test", "GET", None, ok);
        assert!(matched.is_some());
    }
}
