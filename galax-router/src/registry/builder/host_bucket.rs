use std::collections::HashMap;
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use super::super::RouteEntry;
use super::super::fallback::{
    FallbackEntry, RouteChain, catch_all_bare_prefix, extract_static_first_segment,
};
use super::HostBucket;

/// 构建单个 `HostBucket<T>`（独立的 `MatchitRouter` 与按 `min_order` 升序排列的 `fallbacks`）。
pub(super) fn build_host_bucket<T>(
    path_to_routes: HashMap<String, Vec<Arc<RouteEntry<T>>>>,
) -> HostBucket<T> {
    let mut router = MatchitRouter::new();
    let mut fallbacks: Vec<FallbackEntry<T>> = Vec::new();
    let mut sorted_paths: Vec<(&String, &Vec<Arc<RouteEntry<T>>>)> =
        path_to_routes.iter().collect();
    sorted_paths.sort_by(|(a, _), (b, _)| {
        a.ends_with("{*path}")
            .cmp(&b.ends_with("{*path}"))
            .then_with(|| a.cmp(b))
    });

    let mut min_order = i32::MAX;
    for (path, chain_routes) in sorted_paths {
        let mut chain_routes = chain_routes.clone();
        chain_routes.sort_by_key(|e| e.route.order);
        if let Some(first) = chain_routes.first() {
            min_order = min_order.min(first.route.order);
        }
        let chain = RouteChain {
            routes: chain_routes,
        };
        match router.insert(path, chain.clone()) {
            Ok(()) => {
                if let Some(bare) = catch_all_bare_prefix(path) {
                    let candidates = if bare == "/" {
                        vec![bare.clone()]
                    } else {
                        vec![bare.clone(), format!("{bare}/")]
                    };
                    for bare_path in candidates {
                        if router.insert(&bare_path, chain.clone()).is_err() {
                            let duplicate = fallbacks.iter().any(|f| {
                                f.paths.len() == 1
                                    && f.paths.first().is_some_and(|(p, _)| p == path)
                            });
                            if !duplicate {
                                let first_seg = extract_static_first_segment(path);
                                fallbacks.push(FallbackEntry {
                                    paths: vec![(path.clone(), first_seg)],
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
                let first_seg = extract_static_first_segment(path);
                fallbacks.push(FallbackEntry {
                    paths: vec![(path.clone(), first_seg)],
                    chain,
                });
            }
        }
    }

    fallbacks.sort_by_key(|f| {
        f.chain
            .routes
            .iter()
            .map(|e| e.route.order)
            .min()
            .unwrap_or(i32::MAX)
    });

    HostBucket {
        router,
        fallbacks,
        min_order,
        path_entries: Arc::new(path_to_routes),
    }
}
