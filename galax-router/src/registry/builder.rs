use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use galax_model::RouteDefinition;

use crate::RouteRegistryError;
use crate::route::{CompiledHostPattern, Route};

use super::RouteEntry;
use super::fallback::{FallbackEntry, RouteChain};
use super::path_util::{format_matchit_path, validate_wildcard_placement};

mod host_bucket;

use host_bucket::build_host_bucket;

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
fn extract_formatted_patterns(route: &Route) -> Result<Vec<String>, RouteRegistryError> {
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
        return Err(RouteRegistryError::MissingPath {
            route_id: route.id.clone(),
        });
    }
    Ok(formatted_patterns)
}

/// 根据路由定义列表与载荷构造回调构建按 Host 分桶的多级路由索引。
pub(crate) fn build_registry_buckets<T, F>(
    definitions: Vec<RouteDefinition>,
    mut build_payload: F,
) -> Result<BuiltBuckets<T>, RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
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
        let data = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.clone(),
            source,
        })?;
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
struct IncrementalIndexState<T> {
    entries: HashMap<String, Arc<RouteEntry<T>>>,
    route_targets: HashMap<String, BucketTargets>,
    removed_entries: Vec<Arc<RouteEntry<T>>>,
    inserted_entries: Vec<(Arc<RouteEntry<T>>, Vec<String>)>,
    dirty_global: bool,
    dirty_exact: HashSet<String>,
    dirty_wildcard: HashSet<String>,
}

/// 基于现有桶映射执行局部增量重建（Cow 复用所有未受影响的 `Arc<HostBucket<T>>`）。
pub(crate) fn apply_incremental_bucket_changes<T, F>(
    params: IncrementalReindexParams<'_, T>,
    mut build_payload: F,
) -> Result<BuiltBuckets<T>, RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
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
    let mut state = IncrementalIndexState {
        entries: base_entries.clone(),
        route_targets: base_route_targets.clone(),
        removed_entries: Vec::with_capacity(removals.len()),
        inserted_entries: Vec::with_capacity(upserts.len()),
        dirty_global: false,
        dirty_exact: HashSet::new(),
        dirty_wildcard: HashSet::new(),
    };
    apply_route_removals(&mut state, removals);
    apply_route_upserts(&mut state, upserts, &mut build_payload)?;
    let (global_paths, exact_paths, wildcard_paths) =
        build_dirty_path_maps(&state, base_global, base_exact, base_wildcard);

    Ok(BuiltBuckets {
        entries: state.entries,
        exact_buckets: rebuild_exact_buckets(base_exact, &state.dirty_exact, exact_paths),
        wildcard_buckets: rebuild_wildcard_buckets(
            base_wildcard,
            &state.dirty_wildcard,
            wildcard_paths,
        ),
        global_bucket: rebuild_global_bucket(base_global, global_paths),
        route_targets: state.route_targets,
    })
}

/// 删除旧路由并记录其影响的 Host 桶。
fn apply_route_removals<T>(state: &mut IncrementalIndexState<T>, removals: &[String]) {
    for id in removals {
        if let Some(old_entry) = state.entries.remove(id) {
            if let Some(targets) = state.route_targets.remove(id) {
                mark_targets(
                    &targets,
                    &mut state.dirty_global,
                    &mut state.dirty_exact,
                    &mut state.dirty_wildcard,
                );
            }
            state.removed_entries.push(old_entry);
        }
    }
}

/// 插入或替换路由，并构建对应的编译载荷。
fn apply_route_upserts<T, F>(
    state: &mut IncrementalIndexState<T>,
    upserts: Vec<RouteDefinition>,
    build_payload: &mut F,
) -> Result<(), RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    for definition in upserts {
        let route = Arc::new(Route::from(definition));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let data = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.clone(),
            source,
        })?;
        let new_entry = Arc::new(RouteEntry { route, data });
        let route_id = new_entry.route.id.clone();
        if let Some(old_targets) = state
            .route_targets
            .insert(route_id.clone(), targets.clone())
        {
            mark_targets(
                &old_targets,
                &mut state.dirty_global,
                &mut state.dirty_exact,
                &mut state.dirty_wildcard,
            );
        }
        mark_targets(
            &targets,
            &mut state.dirty_global,
            &mut state.dirty_exact,
            &mut state.dirty_wildcard,
        );
        if let Some(old_entry) = state.entries.insert(route_id, new_entry.clone()) {
            state.removed_entries.push(old_entry);
        }
        state.inserted_entries.push((new_entry, formatted_patterns));
    }
    Ok(())
}

/// 复制受影响的路径索引，并移除/加入本次变更路由。
fn build_dirty_path_maps<T>(
    state: &IncrementalIndexState<T>,
    base_global: &Arc<HostBucket<T>>,
    base_exact: &HashMap<String, Arc<HostBucket<T>>>,
    base_wildcard: &HashMap<String, Arc<HostBucket<T>>>,
) -> (
    Option<PathEntriesMap<T>>,
    HostBucketPathsMap<T>,
    HostBucketPathsMap<T>,
) {
    let mut global_paths = state
        .dirty_global
        .then(|| (*base_global.path_entries).clone());
    let mut exact_paths = clone_dirty_paths(&state.dirty_exact, base_exact);
    let mut wildcard_paths = clone_dirty_paths(&state.dirty_wildcard, base_wildcard);
    {
        let mut dirty_maps = DirtyPathMaps {
            global: &mut global_paths,
            exact: &mut exact_paths,
            wildcard: &mut wildcard_paths,
            dirty_exact: &state.dirty_exact,
            dirty_wildcard: &state.dirty_wildcard,
        };
        for entry in &state.removed_entries {
            let patterns = formatted_route_patterns(&entry.route);
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.remove_route(&targets, &patterns, &entry.route.id);
        }
        for (entry, patterns) in &state.inserted_entries {
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.add_route(&targets, patterns, entry);
        }
    }
    (global_paths, exact_paths, wildcard_paths)
}

/// 复制指定 Host 桶已有的路径索引；不存在的桶返回空映射。
fn clone_dirty_paths<T>(
    dirty_keys: &HashSet<String>,
    buckets: &HashMap<String, Arc<HostBucket<T>>>,
) -> HostBucketPathsMap<T> {
    let mut paths = HashMap::with_capacity(dirty_keys.len());
    for key in dirty_keys {
        let bucket_paths = buckets
            .get(key)
            .map(|bucket| (*bucket.path_entries).clone())
            .unwrap_or_default();
        paths.insert(key.clone(), bucket_paths);
    }
    paths
}

fn rebuild_global_bucket<T>(
    base_global: &Arc<HostBucket<T>>,
    paths: Option<PathEntriesMap<T>>,
) -> Arc<HostBucket<T>> {
    paths
        .map(|paths| Arc::new(build_host_bucket(paths)))
        .unwrap_or_else(|| base_global.clone())
}

fn rebuild_exact_buckets<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    dirty_keys: &HashSet<String>,
    mut paths: HostBucketPathsMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    let mut buckets = base.clone();
    for key in dirty_keys {
        replace_bucket(&mut buckets, key, paths.remove(key));
    }
    buckets
}

fn rebuild_wildcard_buckets<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    dirty_keys: &HashSet<String>,
    mut paths: HostBucketPathsMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    let mut buckets = base.clone();
    for key in dirty_keys {
        replace_bucket(&mut buckets, key, paths.remove(key));
    }
    buckets
}

fn replace_bucket<T>(
    buckets: &mut HashMap<String, Arc<HostBucket<T>>>,
    key: &str,
    paths: Option<PathEntriesMap<T>>,
) {
    match paths {
        Some(paths) if !paths.is_empty() => {
            buckets.insert(key.to_string(), Arc::new(build_host_bucket(paths)));
        }
        _ => {
            buckets.remove(key);
        }
    }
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
