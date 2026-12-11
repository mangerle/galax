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

mod incremental;

pub(crate) use incremental::{IncrementalReindexParams, apply_incremental_bucket_changes};
