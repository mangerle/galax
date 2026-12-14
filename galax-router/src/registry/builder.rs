use std::collections::HashMap;
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use galax_model::RouteDefinition;

use crate::RouteRegistryError;
use crate::route::{CompiledHostPattern, Route, StringInterner};

use super::RouteEntry;
use super::fallback::{FallbackEntry, RouteChain};
use super::path_util::{format_matchit_path, validate_wildcard_placement};

mod host_bucket;
mod incremental;

use host_bucket::build_host_bucket;
pub(crate) use host_bucket::{request_lookup_shards, shard_key_for_segments};
pub(crate) use incremental::{IncrementalReindexParams, apply_incremental_bucket_changes};

pub(crate) type PathBuilderMap<T> = HashMap<Arc<str>, Vec<Arc<RouteEntry<T>>>>;
pub(crate) type PathEntriesMap<T> = HashMap<Arc<str>, RouteChain<T>>;
type HostBucketPathsMap<T> = HashMap<String, PathBuilderMap<T>>;

/// 单个 Host 桶内部按路径静态前缀切分的分片键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BucketShardKey {
    /// 根路径、参数首段或全通配路由（`/`、`/**`、`/{id}/...`）
    Unprefixed,
    /// 确定首段且次段为参数/通配/缺失（`/api`、`/api/**`、`/api/{id}`）
    Prefix1(u16),
    /// 前两段均为静态字面量（`/api/v1/users`、`/api/42/**`）
    Prefix2(u16),
}

/// 最小调度分片单元：包裹单一局部 `MatchitRouter` 与冲突回退链。
///
/// 百万级路由变更少量路径时，仅需克隆与重建命中的单个 `LeafBucket`，其余未受影响分片
/// 通过 `Arc::clone` 零拷贝复用，将全桶重插耗时降至亚毫秒级。
pub(crate) struct LeafBucket<T = ()> {
    pub(crate) router: MatchitRouter<RouteChain<T>>,
    pub(crate) fallbacks: Vec<FallbackEntry<T>>,
    /// 叶子分片内最小 `order`（空分片为 `i32::MAX`），用于跨分片 O(1) 剪枝。
    pub(crate) min_order: i32,
    /// 该叶子分片包含的路径索引映射，供局部增量重构复制。
    path_entries: Arc<PathEntriesMap<T>>,
}

/// 单个 Host 维度下的分片路由索引桶。
pub(crate) struct HostBucket<T = ()> {
    pub(crate) unprefixed: Option<Arc<LeafBucket<T>>>,
    pub(crate) seg1_shards: HashMap<u16, Arc<LeafBucket<T>>>,
    pub(crate) seg2_shards: HashMap<u16, Arc<LeafBucket<T>>>,
    /// 桶内全部路由的最小 `order`（空桶为 `i32::MAX`），用于跨 Host 桶跳过全局桶扫描。
    pub(crate) min_order: i32,
}

impl<T> HostBucket<T> {
    #[inline]
    pub(crate) fn leaf_by_key(&self, key: BucketShardKey) -> Option<&Arc<LeafBucket<T>>> {
        match key {
            BucketShardKey::Unprefixed => self.unprefixed.as_ref(),
            BucketShardKey::Prefix1(idx) => self.seg1_shards.get(&idx),
            BucketShardKey::Prefix2(idx) => self.seg2_shards.get(&idx),
        }
    }

    pub(crate) fn recompute_min_order(&mut self) {
        let mut min_order = i32::MAX;
        if let Some(ref leaf) = self.unprefixed {
            min_order = min_order.min(leaf.min_order);
        }
        for leaf in self.seg1_shards.values() {
            min_order = min_order.min(leaf.min_order);
        }
        for leaf in self.seg2_shards.values() {
            min_order = min_order.min(leaf.min_order);
        }
        self.min_order = min_order;
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.unprefixed.is_none() && self.seg1_shards.is_empty() && self.seg2_shards.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn iter_leaves(&self) -> impl Iterator<Item = &LeafBucket<T>> {
        self.unprefixed
            .as_deref()
            .into_iter()
            .chain(self.seg1_shards.values().map(Arc::as_ref))
            .chain(self.seg2_shards.values().map(Arc::as_ref))
    }
}

/// 构建期输出的分桶路由索引集合（不额外保存冗余 `route_targets` 百万级映射，并以 `Arc<str>` 复用键）。
pub(crate) struct BuiltBuckets<T = ()> {
    pub(crate) entries: HashMap<Arc<str>, Arc<RouteEntry<T>>>,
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

/// 校验并提取一条路由格式化后的路径模式列表（驻留为 `Arc<str>` 跨树与分片共享）。
fn extract_formatted_patterns(route: &Route) -> Result<Vec<Arc<str>>, RouteRegistryError> {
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
            formatted_patterns.push(Arc::from(formatted));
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
        let route = Arc::new(Route::from_def_interned(def, &mut pool));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let data = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.to_string(),
            source,
        })?;
        let route_id = Arc::clone(&route.id);
        let entry = Arc::new(RouteEntry { route, data });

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
        entries,
        exact_buckets,
        wildcard_buckets,
        global_bucket,
    })
}
