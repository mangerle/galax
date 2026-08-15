pub mod fallback;
pub mod path_util;

#[cfg(test)]
mod tests;

pub(crate) use fallback::FallbackEntry;
pub use fallback::RouteChain;
pub(crate) use path_util::*;

use crate::route::Route;
use fallback::{catch_all_bare_prefix, matches_fallback_path, matches_fallback_path_constrained};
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
                .expect("RouteChain.routes 恒非空:链仅由注册了路径的路由构建")
        });

        Ok(Self {
            routes,
            router,
            fallbacks,
        })
    }

    /// 匹配请求。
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
        let query_cache: RefCell<Option<HashMap<String, String>>> = RefCell::new(None);

        // 1. 首选在 matchit 树中进行路径检索，获取候选路由链
        let matched = self.router.at(path).ok();

        // 2. 按 order 顺序遍历候选路由链，短路校验断言
        if let Some(matched) = matched {
            for route in &matched.value.routes {
                let is_matched = route.matches_predicates(method, &mut get_header, |q_name| {
                    let mut cache = query_cache.borrow_mut();
                    if cache.is_none() {
                        *cache = query_str.map(parse_query_params);
                    }
                    cache.as_ref().and_then(|m| m.get(q_name).cloned())
                });

                if is_matched {
                    let params = if matched.params.is_empty() {
                        Vec::new()
                    } else {
                        let mut p = Vec::with_capacity(matched.params.len());
                        for (k, v) in matched.params.iter() {
                            p.push((k.to_string(), v.to_string()));
                        }
                        p
                    };
                    return Some((route, params));
                }
            }
        }

        // 3. 树未命中或断言全部失败时，回退链评估
        for entry in &self.fallbacks {
            let Some(pattern) = entry
                .paths
                .iter()
                .find(|p| matches_fallback_path_constrained(path, p))
            else {
                continue;
            };
            for route in &entry.chain.routes {
                let is_matched = route.matches_predicates(method, &mut get_header, |q_name| {
                    let mut cache = query_cache.borrow_mut();
                    if cache.is_none() {
                        *cache = query_str.map(parse_query_params);
                    }
                    cache.as_ref().and_then(|m| m.get(q_name).cloned())
                });

                if is_matched {
                    let params = matches_fallback_path(path, pattern).unwrap_or_default();
                    return Some((route, params));
                }
            }
        }

        None
    }

    /// 获取所有的路由列表。
    pub fn routes(&self) -> &HashMap<String, Arc<Route>> {
        &self.routes
    }
}
