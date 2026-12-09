use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use galax_common::RouteDefinition;

use crate::route::{CompiledHostPattern, Route};

use super::RouteEntry;
use super::fallback::{
    FallbackEntry, RouteChain, catch_all_bare_prefix, extract_static_first_segment,
};
use super::path_util::{format_matchit_path, validate_wildcard_placement};

type PathEntriesMap<T> = HashMap<String, Vec<Arc<RouteEntry<T>>>>;
type HostBucketPathsMap<T> = HashMap<String, PathEntriesMap<T>>;

/// 单个 Host 维度下的独立路由索引桶（包含独立的 Radix Tree 与冲突回退链）。
///
/// 通过按 Host 分桶，不同域名的同路径路由（如 100 个域名的 `/api/**`）彻底隔离在
/// 各自的 `MatchitRouter` 中，且单桶冲突产生的 `fallbacks` 不会拖累其他域名的快速路径。
pub(crate) struct HostBucket<T = ()> {
    pub(crate) router: MatchitRouter<RouteChain<T>>,
    pub(crate) fallbacks: Vec<FallbackEntry<T>>,
    /// 桶内所有路由的最小 `order`（空桶为 `i32::MAX`），用于跨桶剪枝跳过全局桶扫描。
    pub(crate) min_order: i32,
}

/// 构建期输出的分桶路由索引集合（以 `Arc<HostBucket<T>>` 包装，支持增量 Cow 局部重建）。
pub(crate) struct BuiltBuckets<T = ()> {
    pub(crate) entries: HashMap<String, Arc<RouteEntry<T>>>,
    pub(crate) exact_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: Arc<HostBucket<T>>,
}

/// 单条路由归属的目标桶集合，供全量构建与增量重建共享。
struct BucketTargets {
    is_global: bool,
    exact: Vec<String>,
    wildcard: Vec<String>,
}

/// 提取一条路由命中的所有 Host 桶归属（全局桶 / 精确 Host 桶 / 通配后缀桶）。
fn collect_route_bucket_targets(route: &Route) -> BucketTargets {
    let hosts = route.compiled_hosts();
    if hosts.is_empty() || hosts.iter().any(|h| matches!(h, CompiledHostPattern::Any)) {
        return BucketTargets {
            is_global: true,
            exact: Vec::new(),
            wildcard: Vec::new(),
        };
    }
    let mut exact = Vec::new();
    let mut wildcard = Vec::new();
    for host_pat in hosts {
        match host_pat {
            CompiledHostPattern::Exact(h) => exact.push(h.clone()),
            CompiledHostPattern::WildcardSuffix(p) => {
                wildcard.push(p.strip_prefix("*.").unwrap_or(p).to_string());
            }
            CompiledHostPattern::Any => {}
        }
    }
    BucketTargets {
        is_global: false,
        exact,
        wildcard,
    }
}

/// 校验并提取一条路由格式化后的路径模式列表。
fn extract_formatted_patterns(route: &Route) -> anyhow::Result<Vec<String>> {
    let mut formatted_patterns = Vec::new();
    if let Some(paths) = &route.predicates.path {
        for path_pattern in paths {
            let formatted = format_matchit_path(path_pattern);
            if !validate_wildcard_placement(path_pattern) {
                log::warn!(
                    "路由 [{}] 的路径模式 [{}] 含非末尾通配符,将按字面量注册,不会匹配任何请求",
                    route.id,
                    path_pattern
                );
            }
            formatted_patterns.push(formatted);
        }
    }
    if formatted_patterns.is_empty() {
        anyhow::bail!(
            "路由 [{}] 未配置 path 断言——至少需要指定一条路径模式",
            route.id
        );
    }
    Ok(formatted_patterns)
}

/// 根据路由定义列表与载荷构造回调构建按 Host 分桶的多级路由索引。
pub(crate) fn build_registry_buckets<T, F>(
    definitions: Vec<RouteDefinition>,
    mut build_payload: F,
) -> anyhow::Result<BuiltBuckets<T>>
where
    F: FnMut(&Arc<Route>) -> anyhow::Result<T>,
{
    let mut entries = HashMap::new();
    let mut global_paths: PathEntriesMap<T> = HashMap::new();
    let mut exact_paths: HostBucketPathsMap<T> = HashMap::new();
    let mut wildcard_paths: HostBucketPathsMap<T> = HashMap::new();

    for def in definitions {
        let route_id = def.id.clone();
        if entries.contains_key(&route_id) {
            log::warn!("路由 id [{}] 重复定义,已忽略后出现的定义", route_id);
            continue;
        }
        let route = Arc::new(Route::from(def));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let data = build_payload(&route)?;
        let entry = Arc::new(RouteEntry { route, data });

        if targets.is_global {
            for pattern in &formatted_patterns {
                global_paths
                    .entry(pattern.clone())
                    .or_default()
                    .push(entry.clone());
            }
        } else {
            for host in targets.exact {
                let bucket_map = exact_paths.entry(host).or_default();
                for pattern in &formatted_patterns {
                    bucket_map
                        .entry(pattern.clone())
                        .or_default()
                        .push(entry.clone());
                }
            }
            for pat in targets.wildcard {
                let bucket_map = wildcard_paths.entry(pat).or_default();
                for pattern in &formatted_patterns {
                    bucket_map
                        .entry(pattern.clone())
                        .or_default()
                        .push(entry.clone());
                }
            }
        }

        entries.insert(route_id, entry);
    }

    let global_bucket = Arc::new(build_host_bucket(global_paths));
    let exact_buckets = exact_paths
        .into_iter()
        .map(|(k, map)| (k, Arc::new(build_host_bucket(map))))
        .collect();
    let wildcard_buckets = wildcard_paths
        .into_iter()
        .map(|(k, map)| (k, Arc::new(build_host_bucket(map))))
        .collect();

    Ok(BuiltBuckets {
        entries,
        exact_buckets,
        wildcard_buckets,
        global_bucket,
    })
}

/// 基于现有桶映射执行局部增量重建（Cow 复用所有未受影响的 `Arc<HostBucket<T>>`）。
pub(crate) fn apply_incremental_bucket_changes<T, F>(
    base_entries: &HashMap<String, Arc<RouteEntry<T>>>,
    base_exact: &HashMap<String, Arc<HostBucket<T>>>,
    base_wildcard: &HashMap<String, Arc<HostBucket<T>>>,
    base_global: &Arc<HostBucket<T>>,
    upserts: Vec<RouteDefinition>,
    removals: &[String],
    mut build_payload: F,
) -> anyhow::Result<BuiltBuckets<T>>
where
    F: FnMut(&Arc<Route>) -> anyhow::Result<T>,
{
    let mut entries = base_entries.clone();
    let mut dirty_global = false;
    let mut dirty_exact: HashSet<String> = HashSet::new();
    let mut dirty_wildcard: HashSet<String> = HashSet::new();

    let mark_dirty =
        |route: &Route, dg: &mut bool, de: &mut HashSet<String>, dw: &mut HashSet<String>| {
            let targets = collect_route_bucket_targets(route);
            if targets.is_global {
                *dg = true;
            } else {
                for h in targets.exact {
                    de.insert(h);
                }
                for w in targets.wildcard {
                    dw.insert(w);
                }
            }
        };

    for id in removals {
        if let Some(old_entry) = entries.remove(id) {
            mark_dirty(
                &old_entry.route,
                &mut dirty_global,
                &mut dirty_exact,
                &mut dirty_wildcard,
            );
        }
    }

    for def in upserts {
        let route = Arc::new(Route::from(def));
        let _ = extract_formatted_patterns(&route)?;
        let data = build_payload(&route)?;
        let new_entry = Arc::new(RouteEntry { route, data });
        mark_dirty(
            &new_entry.route,
            &mut dirty_global,
            &mut dirty_exact,
            &mut dirty_wildcard,
        );
        if let Some(old_entry) = entries.insert(new_entry.route.id.clone(), new_entry) {
            mark_dirty(
                &old_entry.route,
                &mut dirty_global,
                &mut dirty_exact,
                &mut dirty_wildcard,
            );
        }
    }

    let mut dirty_global_paths: PathEntriesMap<T> = HashMap::new();
    let mut dirty_exact_paths: HostBucketPathsMap<T> = HashMap::new();
    let mut dirty_wildcard_paths: HostBucketPathsMap<T> = HashMap::new();

    if dirty_global || !dirty_exact.is_empty() || !dirty_wildcard.is_empty() {
        for entry in entries.values() {
            let route = &entry.route;
            let targets = collect_route_bucket_targets(route);
            if targets.is_global {
                if dirty_global {
                    for p in route.predicates.path.as_deref().unwrap_or(&[]) {
                        dirty_global_paths
                            .entry(format_matchit_path(p))
                            .or_default()
                            .push(entry.clone());
                    }
                }
            } else {
                for h in targets.exact {
                    if dirty_exact.contains(&h) {
                        let map = dirty_exact_paths.entry(h).or_default();
                        for p in route.predicates.path.as_deref().unwrap_or(&[]) {
                            map.entry(format_matchit_path(p))
                                .or_default()
                                .push(entry.clone());
                        }
                    }
                }
                for w in targets.wildcard {
                    if dirty_wildcard.contains(&w) {
                        let map = dirty_wildcard_paths.entry(w).or_default();
                        for p in route.predicates.path.as_deref().unwrap_or(&[]) {
                            map.entry(format_matchit_path(p))
                                .or_default()
                                .push(entry.clone());
                        }
                    }
                }
            }
        }
    }

    let global_bucket = if dirty_global {
        Arc::new(build_host_bucket(dirty_global_paths))
    } else {
        base_global.clone()
    };

    let mut exact_buckets = base_exact.clone();
    for key in dirty_exact {
        if let Some(map) = dirty_exact_paths.remove(&key) {
            exact_buckets.insert(key, Arc::new(build_host_bucket(map)));
        } else {
            exact_buckets.remove(&key);
        }
    }

    let mut wildcard_buckets = base_wildcard.clone();
    for key in dirty_wildcard {
        if let Some(map) = dirty_wildcard_paths.remove(&key) {
            wildcard_buckets.insert(key, Arc::new(build_host_bucket(map)));
        } else {
            wildcard_buckets.remove(&key);
        }
    }

    Ok(BuiltBuckets {
        entries,
        exact_buckets,
        wildcard_buckets,
        global_bucket,
    })
}

/// 构建单个 `HostBucket<T>`（独立的 `MatchitRouter` 与按 `min_order` 升序排列的 `fallbacks`）。
fn build_host_bucket<T>(path_to_routes: HashMap<String, Vec<Arc<RouteEntry<T>>>>) -> HostBucket<T> {
    let mut router = MatchitRouter::new();
    let mut fallbacks: Vec<FallbackEntry<T>> = Vec::new();
    let mut path_entries: Vec<(String, Vec<Arc<RouteEntry<T>>>)> =
        path_to_routes.into_iter().collect();
    path_entries.sort_by(|(a, _), (b, _)| {
        a.ends_with("{*path}")
            .cmp(&b.ends_with("{*path}"))
            .then_with(|| a.cmp(b))
    });

    let mut min_order = i32::MAX;
    for (path, mut chain_routes) in path_entries {
        chain_routes.sort_by_key(|e| e.route.order);
        if let Some(first) = chain_routes.first() {
            min_order = min_order.min(first.route.order);
        }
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
                                    && f.paths.first().is_some_and(|(p, _)| p == &path)
                            });
                            if !duplicate {
                                let first_seg = extract_static_first_segment(&path);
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
                let first_seg = extract_static_first_segment(&path);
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
    }
}
