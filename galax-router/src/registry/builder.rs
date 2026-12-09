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
    /// 桶内路径到候选路由链的不可变索引，供增量重建只复制受影响桶。
    path_entries: Arc<PathEntriesMap<T>>,
}

/// 构建期输出的分桶路由索引集合（以 `Arc<HostBucket<T>>` 包装，支持增量 Cow 局部重建）。
pub(crate) struct BuiltBuckets<T = ()> {
    pub(crate) entries: HashMap<String, Arc<RouteEntry<T>>>,
    pub(crate) exact_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: Arc<HostBucket<T>>,
    pub(crate) route_targets: HashMap<String, BucketTargets>,
}

/// 单条路由归属的目标桶集合，供全量构建与增量重建共享。
#[derive(Clone)]
pub(crate) struct BucketTargets {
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
    let mut route_targets = HashMap::with_capacity(definitions.len());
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
        route_targets.insert(route_id.clone(), targets.clone());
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
        route_targets,
    })
}

/// 增量路由重建所需的现有索引与变更集合。
pub(crate) struct IncrementalReindexParams<'a, T> {
    pub(crate) entries: &'a HashMap<String, Arc<RouteEntry<T>>>,
    pub(crate) exact_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: &'a Arc<HostBucket<T>>,
    pub(crate) route_targets: &'a HashMap<String, BucketTargets>,
    pub(crate) upserts: Vec<RouteDefinition>,
    pub(crate) removals: &'a [String],
}

/// 基于现有桶映射执行局部增量重建（Cow 复用所有未受影响的 `Arc<HostBucket<T>>`）。
pub(crate) fn apply_incremental_bucket_changes<T, F>(
    params: IncrementalReindexParams<'_, T>,
    mut build_payload: F,
) -> anyhow::Result<BuiltBuckets<T>>
where
    F: FnMut(&Arc<Route>) -> anyhow::Result<T>,
{
    let IncrementalReindexParams {
        entries: base_entries,
        exact_buckets: base_exact,
        wildcard_buckets: base_wildcard,
        global_bucket: base_global,
        route_targets: base_route_targets,
        upserts,
        removals,
    } = params;
    let mut entries = base_entries.clone();
    let mut route_targets = base_route_targets.clone();
    let mut dirty_global = false;
    let mut dirty_exact: HashSet<String> = HashSet::new();
    let mut dirty_wildcard: HashSet<String> = HashSet::new();
    let mut removed_entries: Vec<Arc<RouteEntry<T>>> = Vec::with_capacity(removals.len());
    let mut inserted_entries: Vec<(Arc<RouteEntry<T>>, Vec<String>)> =
        Vec::with_capacity(upserts.len());

    for id in removals {
        if let Some(old_entry) = entries.remove(id) {
            if let Some(targets) = route_targets.remove(id) {
                mark_targets(
                    &targets,
                    &mut dirty_global,
                    &mut dirty_exact,
                    &mut dirty_wildcard,
                );
            }
            removed_entries.push(old_entry);
        }
    }

    for def in upserts {
        let route = Arc::new(Route::from(def));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let data = build_payload(&route)?;
        let new_entry = Arc::new(RouteEntry { route, data });
        if let Some(old_targets) = route_targets.insert(new_entry.route.id.clone(), targets.clone())
        {
            mark_targets(
                &old_targets,
                &mut dirty_global,
                &mut dirty_exact,
                &mut dirty_wildcard,
            );
        }
        mark_targets(
            &targets,
            &mut dirty_global,
            &mut dirty_exact,
            &mut dirty_wildcard,
        );
        if let Some(old_entry) = entries.insert(new_entry.route.id.clone(), new_entry.clone()) {
            removed_entries.push(old_entry);
        }
        inserted_entries.push((new_entry, formatted_patterns));
    }

    let mut dirty_global_paths = dirty_global.then(|| (*base_global.path_entries).clone());
    let mut dirty_exact_paths: HostBucketPathsMap<T> = HashMap::with_capacity(dirty_exact.len());
    for key in &dirty_exact {
        let paths = base_exact
            .get(key)
            .map(|bucket| (*bucket.path_entries).clone())
            .unwrap_or_default();
        dirty_exact_paths.insert(key.clone(), paths);
    }
    let mut dirty_wildcard_paths: HostBucketPathsMap<T> =
        HashMap::with_capacity(dirty_wildcard.len());
    for key in &dirty_wildcard {
        let paths = base_wildcard
            .get(key)
            .map(|bucket| (*bucket.path_entries).clone())
            .unwrap_or_default();
        dirty_wildcard_paths.insert(key.clone(), paths);
    }

    {
        let mut dirty_maps = DirtyPathMaps {
            global: &mut dirty_global_paths,
            exact: &mut dirty_exact_paths,
            wildcard: &mut dirty_wildcard_paths,
            dirty_exact: &dirty_exact,
            dirty_wildcard: &dirty_wildcard,
        };
        for entry in &removed_entries {
            let patterns = formatted_route_patterns(&entry.route);
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.remove_route(&targets, &patterns, &entry.route.id);
        }
        for (entry, patterns) in &inserted_entries {
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.add_route(&targets, patterns, entry);
        }
    }

    let global_bucket = match dirty_global_paths {
        Some(paths) => Arc::new(build_host_bucket(paths)),
        None => base_global.clone(),
    };

    let mut exact_buckets = base_exact.clone();
    for key in dirty_exact {
        match dirty_exact_paths.remove(&key) {
            Some(paths) if !paths.is_empty() => {
                exact_buckets.insert(key, Arc::new(build_host_bucket(paths)));
            }
            _ => {
                exact_buckets.remove(&key);
            }
        }
    }

    let mut wildcard_buckets = base_wildcard.clone();
    for key in dirty_wildcard {
        match dirty_wildcard_paths.remove(&key) {
            Some(paths) if !paths.is_empty() => {
                wildcard_buckets.insert(key, Arc::new(build_host_bucket(paths)));
            }
            _ => {
                wildcard_buckets.remove(&key);
            }
        }
    }

    Ok(BuiltBuckets {
        entries,
        exact_buckets,
        wildcard_buckets,
        global_bucket,
        route_targets,
    })
}

fn mark_targets(
    targets: &BucketTargets,
    dirty_global: &mut bool,
    dirty_exact: &mut HashSet<String>,
    dirty_wildcard: &mut HashSet<String>,
) {
    if targets.is_global {
        *dirty_global = true;
    } else {
        dirty_exact.extend(targets.exact.iter().cloned());
        dirty_wildcard.extend(targets.wildcard.iter().cloned());
    }
}

fn formatted_route_patterns(route: &Route) -> Vec<String> {
    route
        .predicates
        .path
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|pattern| format_matchit_path(pattern))
        .collect()
}

struct DirtyPathMaps<'a, T> {
    global: &'a mut Option<PathEntriesMap<T>>,
    exact: &'a mut HostBucketPathsMap<T>,
    wildcard: &'a mut HostBucketPathsMap<T>,
    dirty_exact: &'a HashSet<String>,
    dirty_wildcard: &'a HashSet<String>,
}

impl<T> DirtyPathMaps<'_, T> {
    fn remove_route(&mut self, targets: &BucketTargets, patterns: &[String], route_id: &str) {
        if targets.is_global {
            if let Some(paths) = self.global.as_mut() {
                remove_route_from_path_map(paths, patterns, route_id);
            }
            return;
        }
        for host in &targets.exact {
            if self.dirty_exact.contains(host)
                && let Some(paths) = self.exact.get_mut(host)
            {
                remove_route_from_path_map(paths, patterns, route_id);
            }
        }
        for suffix in &targets.wildcard {
            if self.dirty_wildcard.contains(suffix)
                && let Some(paths) = self.wildcard.get_mut(suffix)
            {
                remove_route_from_path_map(paths, patterns, route_id);
            }
        }
    }

    fn add_route(
        &mut self,
        targets: &BucketTargets,
        patterns: &[String],
        entry: &Arc<RouteEntry<T>>,
    ) {
        if targets.is_global {
            if let Some(paths) = self.global.as_mut() {
                add_route_to_path_map(paths, patterns, entry);
            }
            return;
        }
        for host in &targets.exact {
            if self.dirty_exact.contains(host) {
                add_route_to_path_map(self.exact.entry(host.clone()).or_default(), patterns, entry);
            }
        }
        for suffix in &targets.wildcard {
            if self.dirty_wildcard.contains(suffix) {
                add_route_to_path_map(
                    self.wildcard.entry(suffix.clone()).or_default(),
                    patterns,
                    entry,
                );
            }
        }
    }
}

fn remove_route_from_path_map<T>(
    paths: &mut PathEntriesMap<T>,
    patterns: &[String],
    route_id: &str,
) {
    for pattern in patterns {
        if let Some(routes) = paths.get_mut(pattern) {
            routes.retain(|entry| entry.route.id != route_id);
            if routes.is_empty() {
                paths.remove(pattern);
            }
        }
    }
}

fn add_route_to_path_map<T>(
    paths: &mut PathEntriesMap<T>,
    patterns: &[String],
    entry: &Arc<RouteEntry<T>>,
) {
    for pattern in patterns {
        let routes = paths.entry(pattern.clone()).or_default();
        routes.retain(|existing| existing.route.id != entry.route.id);
        routes.push(entry.clone());
    }
}

/// 构建单个 `HostBucket<T>`（独立的 `MatchitRouter` 与按 `min_order` 升序排列的 `fallbacks`）。
fn build_host_bucket<T>(path_to_routes: HashMap<String, Vec<Arc<RouteEntry<T>>>>) -> HostBucket<T> {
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
