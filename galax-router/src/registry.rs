use crate::predicates::Predicate;
use crate::route::{Route, RouteDefinition};
use matchit::Router as MatchitRouter;
use std::collections::HashMap;
use std::sync::Arc;

/// 路由注册中心（匹配引擎），用于高效检索匹配的路由。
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

            // 寻找路由中的 Path 断言并注册到 matchit 树中
            let mut path_registered = false;
            for pred in &route.predicates {
                if let Predicate::Path(path_pattern) = pred {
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

            // 如果该路由没有显式配置 Path 断言，我们可以提供一个默认的通配路径 "/{*path}" 作为兜底匹配
            if !path_registered {
                log::warn!(
                    "路由 {} 未定义 Path 断言，注册默认通配匹配 '/{}_default_wildcard/*path'",
                    route_id,
                    route_id
                );
                let fallback_path = format!("/{}_default_wildcard/*path", route_id);
                router.insert(fallback_path, route_id.clone())?;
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
    ) -> Option<(&Arc<Route>, HashMap<String, String>)>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        // 1. 首选在 matchit 树中进行路径检索
        let matched = self.router.at(path).ok()?;
        let route_id = matched.value;
        let route = self.routes.get(route_id)?;

        // 提取 matchit 的路径参数，存入 params
        let mut params = HashMap::new();
        for (k, v) in matched.params.iter() {
            params.insert(k.to_string(), v.to_string());
        }

        // 2. 二次过滤：匹配除 Path 之外的所有断言
        for pred in &route.predicates {
            match pred {
                Predicate::Path(_) => {
                    // 路径已在第一步通过 matchit 进行了基础校验
                }
                Predicate::Method(m) => {
                    if !m.eq_ignore_ascii_case(method) {
                        log::debug!(
                            "路由 {} 方法断言不匹配: 期望 {}, 实际 {}",
                            route_id,
                            m,
                            method
                        );
                        return None;
                    }
                }
                Predicate::Header { name, value } => {
                    if let Some(actual_val) = get_header(name) {
                        if actual_val != value {
                            log::debug!(
                                "路由 {} 请求头断言不匹配: 键 {}, 期望值 {}, 实际值 {}",
                                route_id,
                                name,
                                value,
                                actual_val
                            );
                            return None;
                        }
                    } else {
                        log::debug!("路由 {} 请求头断言不匹配: 缺少请求头 {}", route_id, name);
                        return None;
                    }
                }
            }
        }

        Some((route, params))
    }

    /// 获取所有的路由列表。
    pub fn get_routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }
}

/// 格式化路径，使之与 matchit 兼容。
/// 例如把 "/api/**" 转换为 "/api/*path"
fn format_matchit_path(pattern: &str) -> String {
    let mut p = pattern.to_string();
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    // 替换通配符为 matchit 的 *path 语法
    if p.ends_with("/**") {
        p.truncate(p.len() - 3);
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str("*path");
    } else if p.ends_with("/*") {
        p.truncate(p.len() - 2);
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str("*path");
    }
    p
}
