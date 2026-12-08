pub mod fallback;
pub mod path_util;

#[cfg(test)]
mod tests;

pub(crate) use fallback::FallbackEntry;
pub use fallback::RouteChain;
pub(crate) use path_util::*;

use crate::route::Route;
use fallback::{catch_all_bare_prefix, matches_fallback_path};
use galax_common::RouteDefinition;
use matchit::Router as MatchitRouter;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// 路由匹配成功的结果元组：匹配到的运行时路由引用 + 解析出的路径参数对列表
pub type RouteMatch<'a> = (&'a Arc<Route>, Vec<(String, String)>);

pub struct RouteRegistry {
    routes: HashMap<String, Arc<Route>>,
    /// 基于 matchit 的路由检索树，值存储的是候选路由链 RouteChain
    router: MatchitRouter<RouteChain>,
    /// 回退匹配链:与树注册冲突(参数段 vs catch-all)或裸前缀注册冲突的路由链转入,
    /// 树未命中时按最小 order 升序评估,避免单条冲突导致整表构建失败。
    pub(crate) fallbacks: Vec<FallbackEntry>,
}

impl RouteRegistry {
    /// 根据一组路由定义构建注册中心。
    pub fn new(definitions: Vec<RouteDefinition>) -> anyhow::Result<Self> {
        let mut routes = HashMap::new();
        let mut path_to_routes: HashMap<String, Vec<Arc<Route>>> = HashMap::new();

        for def in definitions {
            let route_id = def.id.clone();
            if routes.contains_key(&route_id) {
                log::warn!("路由 id [{}] 重复定义,已忽略后出现的定义", route_id);
                continue;
            }
            let route = Arc::new(Route::from(def));

            let mut path_registered = false;
            if let Some(paths) = &route.predicates.path {
                for path_pattern in paths {
                    let formatted_pattern = format_matchit_path(path_pattern);
                    if !validate_wildcard_placement(path_pattern) {
                        log::warn!(
                            "路由 [{}] 的路径模式 [{}] 含非末尾通配符,将按字面量注册,不会匹配任何请求",
                            route_id,
                            path_pattern
                        );
                    }
                    log::debug!(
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

            if !path_registered {
                anyhow::bail!(
                    "路由 [{}] 未配置 path 断言——至少需要指定一条路径模式",
                    route_id
                );
            }

            routes.insert(route_id, route);
        }

        let mut router = MatchitRouter::new();
        let mut fallbacks: Vec<FallbackEntry> = Vec::new();
        let mut path_entries: Vec<(String, Vec<Arc<Route>>)> = path_to_routes.into_iter().collect();
        path_entries.sort_by(|(a, _), (b, _)| {
            a.ends_with("{*path}")
                .cmp(&b.ends_with("{*path}"))
                .then_with(|| a.cmp(b))
        });
        for (path, mut chain_routes) in path_entries {
            chain_routes.sort_by_key(|r| r.order);
            let chain = RouteChain {
                routes: chain_routes,
            };
            match router.insert(&path, chain.clone()) {
                Ok(()) => {
                    if let Some(bare) = catch_all_bare_prefix(&path) {
                        let candidates = if bare == "/" {
                            vec![bare.clone()]
                        } else {
                            vec![bare.clone(), format!("{bare}/")]
                        };
                        for bare_path in candidates {
                            if router.insert(&bare_path, chain.clone()).is_err() {
                                let duplicate = fallbacks.iter().any(|f| {
                                    f.paths.len() == 1
                                        && f.paths.first().is_some_and(|p| p == &path)
                                });
                                if !duplicate {
                                    fallbacks.push(FallbackEntry {
                                        paths: vec![path.clone()],
                                        chain: chain.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    log::warn!(
                        "路径 [{}] 与已注册路由冲突,转入回退匹配链(order 竞争)",
                        path
                    );
                    fallbacks.push(FallbackEntry {
                        paths: vec![path.clone()],
                        chain,
                    });
                }
            }
        }
        fallbacks.sort_by_key(|f| {
            f.chain
                .routes
                .iter()
                .map(|r| r.order)
                .min()
                .unwrap_or(i32::MAX)
        });

        Ok(Self {
            routes,
            router,
            fallbacks,
        })
    }

    /// 匹配请求（单值 Header 查找便捷方法）。
    pub fn match_route<'a, F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        mut get_header: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str) -> Option<&'a str>,
    {
        self.match_route_multi(path, method, query_str, |name, cb| {
            if let Some(val) = get_header(name) {
                cb(val);
            }
        })
    }

    /// 高性能零分配路由匹配（不提取 `path_params`，供数据面热路径使用）。
    pub fn match_route_fast<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<&Arc<Route>>
    where
        F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
    {
        self.match_route_core(path, method, query_str, get_headers, false)
            .map(|(route, _)| route)
    }

    /// 匹配请求（支持多值 Header 遍历）。
    pub fn match_route_multi<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        get_headers: F,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
    {
        self.match_route_core(path, method, query_str, get_headers, true)
    }

    /// 路由核心匹配实现：统一使用零克隆 Query 借用匹配，按 `need_params` 决定是否提取路径参数。
    fn match_route_core<F>(
        &self,
        path: &str,
        method: &str,
        query_str: Option<&str>,
        mut get_headers: F,
        need_params: bool,
    ) -> Option<RouteMatch<'_>>
    where
        F: FnMut(&str, &mut dyn FnMut(&str) -> bool),
    {
        let query_cache: RefCell<Option<HashMap<String, String>>> = RefCell::new(None);
        let eval_route = |route: &Route, get_hdrs: &mut F| -> bool {
            route.matches_predicates_borrowed(method, get_hdrs, |q_name, check| {
                let mut cache = query_cache.borrow_mut();
                if cache.is_none() {
                    *cache = query_str.map(parse_query_params);
                }
                cache
                    .as_ref()
                    .and_then(|m| m.get(q_name))
                    .is_some_and(|v| check(v))
            })
        };

        // 1. 在 matchit 树中进行路径检索并校验断言，暂存树候选
        let tree_candidate = if let Ok(matched) = self.router.at(path) {
            let mut hit = None;
            for route in &matched.value.routes {
                if eval_route(route, &mut get_headers) {
                    let params = if need_params && !matched.params.is_empty() {
                        let mut p = Vec::with_capacity(matched.params.len());
                        for (k, v) in matched.params.iter() {
                            p.push((k.to_string(), v.to_string()));
                        }
                        p
                    } else {
                        Vec::new()
                    };
                    hit = Some((route, params));
                    break;
                }
            }
            hit
        } else {
            None
        };

        // 若树命中且无 fallback 链，直接快速返回
        if tree_candidate.is_some() && self.fallbacks.is_empty() {
            return tree_candidate;
        }

        // 2. 统一评估回退链，寻找全局最佳（最小 order）路由
        let mut best_candidate = tree_candidate;
        let mut best_order = best_candidate
            .as_ref()
            .map(|(r, _)| r.order)
            .unwrap_or(i32::MAX);

        for entry in &self.fallbacks {
            let min_entry_order = entry
                .chain
                .routes
                .first()
                .map(|r| r.order)
                .unwrap_or(i32::MAX);
            if min_entry_order >= best_order {
                // fallbacks 已按 min_order 升序排列，后续 fallback 不可能超越当前的 best_order
                break;
            }

            let Some(params) = entry
                .paths
                .iter()
                .find_map(|p| matches_fallback_path(path, p))
            else {
                continue;
            };

            for route in &entry.chain.routes {
                if route.order >= best_order {
                    // entry 内部路由已按 order 升序排列，本条目后续路由已不可能优于 best_order
                    break;
                }
                if eval_route(route, &mut get_headers) {
                    best_order = route.order;
                    best_candidate = Some((route, if need_params { params } else { Vec::new() }));
                    break; // 当前条目已找到最佳匹配，由于条目内升序，后续路由 order 必然更大
                }
            }
        }

        best_candidate
    }

    /// 获取所有的路由列表。
    pub fn routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }
}
