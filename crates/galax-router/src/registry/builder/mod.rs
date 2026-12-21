use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use galax_model::RouteDefinition;
use galax_model::route::is_valid_wildcard_placement;

use crate::RouteRegistryError;
use crate::host::CompiledHostPattern;
use crate::registry::RouteEntry;
use crate::registry::bucket::HostBucket;
use crate::registry::entries::RouteEntries;
use crate::registry::pattern::format_matchit_path;
use crate::route::{Route, StringInterner};

mod host_bucket;
mod incremental;

use host_bucket::build_host_bucket;
pub(crate) use incremental::{IncrementalReindexParams, apply_incremental_bucket_changes};

pub(crate) type PathBuilderMap<T> = HashMap<Arc<str>, Vec<Arc<RouteEntry<T>>>>;
type HostBucketPathsMap<T> = HashMap<String, PathBuilderMap<T>>;

/// 构建期输出的分桶路由索引集合（不额外保存冗余 `route_targets` 百万级映射，并以 `Arc<str>` 复用键）。
pub(crate) struct BuiltBuckets<T = ()> {
    pub(crate) entries: RouteEntries<T>,
    pub(crate) exact_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: Arc<HostBucket<T>>,
}

/// 单条路由归属的目标桶集合（按需从 [`Route`] 派生，不常驻百万级副本）。
pub(crate) struct BucketTargets {
    pub(crate) is_global: bool,
    pub(crate) exact: Vec<String>,
    pub(crate) wildcard: Vec<String>,
}

/// 提取一条路由命中的所有 Host 桶归属（全局桶 / 精确 Host 桶 / 通配后缀桶）。
pub(crate) fn collect_route_bucket_targets(route: &Route) -> BucketTargets {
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

/// 校验路由方法断言配置，拒绝空列表或空白方法名导致静默永不匹配的死路由。
///
/// 全量构建与增量重建共用本校验，保证两条注册路径的错误语义一致。
pub(super) fn validate_route_method_predicate(
    definition: &RouteDefinition,
) -> Result<(), RouteRegistryError> {
    if let Some(methods) = definition.predicates.method.as_deref()
        && (methods.is_empty() || methods.iter().any(|m| m.trim().is_empty()))
    {
        return Err(RouteRegistryError::InvalidMethod {
            route_id: definition.id.clone(),
        });
    }
    Ok(())
}

/// 校验并提取一条路由格式化后的路径模式列表（驻留为 `Arc<str>` 跨树与分片共享）。
///
/// 全量构建与增量重建共用本函数，保证通配符校验错误与格式化后去重的语义一致。
pub(super) fn extract_formatted_patterns(
    route: &Route,
) -> Result<Vec<Arc<str>>, RouteRegistryError> {
    let paths = route.predicates.path.as_deref().unwrap_or(&[]);
    let mut formatted_patterns = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for path_pattern in paths {
        if !is_valid_wildcard_placement(path_pattern) {
            return Err(RouteRegistryError::InvalidPathPattern {
                route_id: route.id.to_string(),
                pattern: path_pattern.clone(),
            });
        }
        let formatted: Arc<str> = Arc::from(format_matchit_path(path_pattern));
        if seen.insert(Arc::clone(&formatted)) {
            formatted_patterns.push(formatted);
        }
    }
    if formatted_patterns.is_empty() {
        return Err(RouteRegistryError::MissingPath {
            route_id: route.id.to_string(),
        });
    }
    Ok(formatted_patterns)
}

/// 基于只读路由定义迭代器与字符串驻留池构建多级路由索引（零中间 `Vec<RouteDefinition>` 克隆）。
pub(crate) fn build_registry_buckets_from_iter<'a, I, T, F>(
    definitions: I,
    mut build_payload: F,
) -> Result<BuiltBuckets<T>, RouteRegistryError>
where
    I: IntoIterator<Item = &'a RouteDefinition>,
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    let iter = definitions.into_iter();
    let (lower, _) = iter.size_hint();
    let mut entries: HashMap<Arc<str>, Arc<RouteEntry<T>>> = HashMap::with_capacity(lower);
    let mut global_paths: PathBuilderMap<T> = HashMap::new();
    let mut exact_paths: HostBucketPathsMap<T> = HashMap::new();
    let mut wildcard_paths: HostBucketPathsMap<T> = HashMap::new();
    let mut pool = StringInterner::default();

    for def in iter {
        if entries.contains_key(def.id.as_str()) {
            log::warn!("路由 id [{}] 重复定义,已忽略后出现的定义", def.id);
            continue;
        }
        validate_route_method_predicate(def)?;
        let route = Arc::new(Route::from_def_interned(def, &mut pool));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let payload = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.to_string(),
            source,
        })?;
        let route_id = Arc::clone(&route.id);
        let entry = Arc::new(RouteEntry { route, payload });

        if targets.is_global {
            for pattern in &formatted_patterns {
                global_paths
                    .entry(Arc::clone(pattern))
                    .or_default()
                    .push(entry.clone());
            }
        } else {
            for host in targets.exact {
                let bucket_map = exact_paths.entry(host).or_default();
                for pattern in &formatted_patterns {
                    bucket_map
                        .entry(Arc::clone(pattern))
                        .or_default()
                        .push(entry.clone());
                }
            }
            for pat in targets.wildcard {
                let bucket_map = wildcard_paths.entry(pat).or_default();
                for pattern in &formatted_patterns {
                    bucket_map
                        .entry(Arc::clone(pattern))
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
        entries: RouteEntries::from_map(entries),
        exact_buckets,
        wildcard_buckets,
        global_bucket,
    })
}
