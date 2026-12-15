use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use galax_model::RouteDefinition;
use galax_model::route::is_valid_wildcard_placement;

use crate::RouteRegistryError;
use crate::route::{CompiledHostPattern, Route, StringInterner};

use super::RouteEntry;
use super::fallback::{FallbackEntry, RouteChain};
use super::path_util::format_matchit_path;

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
/// 百万级路由变更少量路径时，仅需重建命中的单个 `LeafBucket`，其余未受影响分片
/// 通过 `Arc::clone` 零拷贝复用，将重建开销限制在单分片规模内。
pub(crate) struct LeafBucket<T = ()> {
    pub(crate) router: MatchitRouter<RouteChain<T>>,
    pub(crate) fallbacks: Vec<FallbackEntry<T>>,
    /// 叶子分片内最小 `order`（空分片为 `i32::MAX`），用于跨分片 O(1) 剪枝。
    pub(crate) min_order: i32,
    /// 该叶子分片包含的路径索引映射，供局部增量重构复制。
    pub(super) path_entries: Arc<PathEntriesMap<T>>,
}

/// 小规模单桶阈值：唯一路径模式数不超过该阈值时走免分片紧凑路径，
/// 消除每次请求对小路由集执行的 `split('/')`、FNV-1a 计算与分片 `HashMap` 探针。
pub(crate) const COMPACT_BUCKET_PATH_THRESHOLD: usize = 256;

/// 单个 Host 维度下的路由索引桶。
///
/// # 设计原理（Why）
/// - `Compact`：当单桶唯一路径模式数 `<= 256` 时，直接按静态前缀层级折叠为最多 3 个直接切片指针，
///   热路径零切段、零哈希计算、零桶内哈希表查找，同时保持跨层级 `order` 竞争与失败回退语义严格一致；
/// - `Sharded`：超过阈值后自动切分为 `Unprefixed` + `seg1_shards` + `seg2_shards`，
///   保证十万/百万级路由场景下局部变更仅重建命中的极小叶子分片。
pub(crate) enum HostBucket<T = ()> {
    Empty,
    Compact {
        leaves: Box<[Arc<LeafBucket<T>>]>,
        min_order: i32,
    },
    Sharded {
        unprefixed: Option<Arc<LeafBucket<T>>>,
        seg1_shards: HashMap<u16, Arc<LeafBucket<T>>>,
        seg2_shards: HashMap<u16, Arc<LeafBucket<T>>>,
        min_order: i32,
    },
}

impl<T> HostBucket<T> {
    #[inline]
    pub(crate) fn min_order(&self) -> i32 {
        match self {
            Self::Empty => i32::MAX,
            Self::Compact { min_order, .. } | Self::Sharded { min_order, .. } => *min_order,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Compact { leaves, .. } => leaves.is_empty(),
            Self::Sharded {
                unprefixed,
                seg1_shards,
                seg2_shards,
                ..
            } => unprefixed.is_none() && seg1_shards.is_empty() && seg2_shards.is_empty(),
        }
    }

    /// 根据分片键获取对应前缀分片叶子，非分片桶返回 `None`。
    #[inline]
    pub(crate) fn leaf_for_shard(&self, shard_key: BucketShardKey) -> Option<&LeafBucket<T>> {
        match self {
            Self::Sharded {
                unprefixed,
                seg1_shards,
                seg2_shards,
                ..
            } => match shard_key {
                BucketShardKey::Unprefixed => unprefixed.as_deref(),
                BucketShardKey::Prefix1(idx) => seg1_shards.get(&idx).map(Arc::as_ref),
                BucketShardKey::Prefix2(idx) => seg2_shards.get(&idx).map(Arc::as_ref),
            },
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn iter_leaves(&self) -> Box<dyn Iterator<Item = &LeafBucket<T>> + '_> {
        match self {
            Self::Empty => Box::new(std::iter::empty()),
            Self::Compact { leaves, .. } => Box::new(leaves.iter().map(Arc::as_ref)),
            Self::Sharded {
                unprefixed,
                seg1_shards,
                seg2_shards,
                ..
            } => Box::new(
                unprefixed
                    .as_deref()
                    .into_iter()
                    .chain(seg1_shards.values().map(Arc::as_ref))
                    .chain(seg2_shards.values().map(Arc::as_ref)),
            ),
        }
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
