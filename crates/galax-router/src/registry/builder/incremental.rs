use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use galax_model::RouteDefinition;

use super::host_bucket::{build_host_bucket, build_leaf_bucket};
use super::{
    BucketTargets, BuiltBuckets, PathBuilderMap, collect_route_bucket_targets,
    extract_formatted_patterns, validate_route_method_predicate,
};
use crate::RouteRegistryError;
use crate::registry::RouteEntry;
use crate::registry::bucket::{
    BucketShardKey, COMPACT_BUCKET_PATH_THRESHOLD, HostBucket, LeafBucket, ShardTable,
    iter_shard_leaves, shard_key_for_segments, shard_table_is_empty,
};
use crate::registry::entries::RouteEntries;
use crate::route::Route;

/// 增量路由重建所需的现有索引与变更集合。
pub(crate) struct IncrementalReindexParams<'a, T> {
    pub(crate) entries: &'a RouteEntries<T>,
    pub(crate) exact_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: &'a Arc<HostBucket<T>>,
    pub(crate) upserts: Vec<RouteDefinition>,
    pub(crate) removals: &'a [String],
}

enum PatternDelta<T> {
    Remove {
        pattern: Arc<str>,
        route_id: Arc<str>,
    },
    Insert {
        pattern: Arc<str>,
        entry: Arc<RouteEntry<T>>,
    },
}

impl<T> Clone for PatternDelta<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Remove { pattern, route_id } => Self::Remove {
                pattern: pattern.clone(),
                route_id: route_id.clone(),
            },
            Self::Insert { pattern, entry } => Self::Insert {
                pattern: pattern.clone(),
                entry: entry.clone(),
            },
        }
    }
}

type ShardDeltaMap<T> = HashMap<BucketShardKey, Vec<PatternDelta<T>>>;
type HostShardDeltaMap<T> = HashMap<String, ShardDeltaMap<T>>;

/// 增量构建结果：同时返回局部重建后的桶索引与变更路由 URI 差集，供引用计数表 O(Delta) 维护。
pub(crate) struct IncrementalBuilt<T> {
    pub(crate) buckets: BuiltBuckets<T>,
    pub(crate) removed_uris: Vec<Arc<str>>,
    pub(crate) inserted_uris: Vec<Arc<str>>,
}

/// 仅对受变更路由命中的 `(HostBucket, BucketShardKey)` 叶子分片执行局部重建，
/// 未命中分片直接通过 `Arc::clone` 复用；条目表按分片结构共享仅复制受影响分片，
/// 桶映射表仍需浅拷贝（O(Host) 指针拷贝）。
pub(crate) fn apply_incremental_bucket_changes<T, F>(
    params: IncrementalReindexParams<'_, T>,
    mut build_payload: F,
) -> Result<IncrementalBuilt<T>, RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    let IncrementalReindexParams {
        entries: base_entries,
        exact_buckets: base_exact,
        wildcard_buckets: base_wildcard,
        global_bucket: base_global,
        upserts,
        removals,
    } = params;

    let removal_ids: HashSet<&str> = removals.iter().map(String::as_str).collect();
    let mut removed_entries: Vec<Arc<RouteEntry<T>>> = Vec::with_capacity(removals.len());
    let mut inserted_entries = Vec::with_capacity(upserts.len());
    let mut inserted_pairs: Vec<(Arc<str>, Arc<RouteEntry<T>>)> = Vec::with_capacity(upserts.len());
    let mut seen_upsert_ids: HashSet<Arc<str>> = HashSet::with_capacity(upserts.len());

    for id in removals {
        if let Some(old_entry) = base_entries.get(id.as_str()) {
            removed_entries.push(old_entry.clone());
        }
    }
    for definition in upserts {
        if !seen_upsert_ids.insert(Arc::from(definition.id.as_str())) {
            log::warn!("路由 id [{}] 重复定义,已忽略后出现的定义", definition.id);
            continue;
        }
        validate_route_method_predicate(&definition)?;
        let route = Arc::new(Route::from(definition));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let payload = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.to_string(),
            source,
        })?;
        let route_id = Arc::clone(&route.id);
        let new_entry = Arc::new(RouteEntry { route, payload });
        if !removal_ids.contains(route_id.as_ref())
            && let Some(old_entry) = base_entries.get(route_id.as_ref())
        {
            removed_entries.push(old_entry.clone());
        }
        inserted_pairs.push((route_id, new_entry.clone()));
        inserted_entries.push((new_entry, formatted_patterns));
    }
    let entries = base_entries.apply_patch(removals, inserted_pairs);

    let mut removed_uris: Vec<Arc<str>> = Vec::with_capacity(removed_entries.len());
    let mut inserted_uris: Vec<Arc<str>> = Vec::with_capacity(inserted_entries.len());
    let mut deltas = DeltaTables::<T>::new();
    for old_entry in &removed_entries {
        removed_uris.push(Arc::clone(&old_entry.route.uri));
        let targets = collect_route_bucket_targets(&old_entry.route);
        for pattern in extract_formatted_patterns(&old_entry.route)? {
            let delta = PatternDelta::Remove {
                pattern: pattern.clone(),
                route_id: old_entry.route.id.clone(),
            };
            deltas.push(&targets, &pattern, delta);
        }
    }
    for (entry, patterns) in &inserted_entries {
        inserted_uris.push(Arc::clone(&entry.route.uri));
        let targets = collect_route_bucket_targets(&entry.route);
        for pattern in patterns {
            let delta = PatternDelta::Insert {
                pattern: pattern.clone(),
                entry: entry.clone(),
            };
            deltas.push(&targets, pattern, delta);
        }
    }

    let DeltaTables {
        global: global_deltas,
        exact: exact_deltas,
        wildcard: wildcard_deltas,
    } = deltas;
    let global_bucket = apply_host_bucket_deltas(base_global, global_deltas);
    let exact_buckets = rebuild_host_bucket_map(base_exact, exact_deltas);
    let wildcard_buckets = rebuild_host_bucket_map(base_wildcard, wildcard_deltas);

    Ok(IncrementalBuilt {
        buckets: BuiltBuckets {
            entries,
            exact_buckets,
            wildcard_buckets,
            global_bucket,
        },
        removed_uris,
        inserted_uris,
    })
}

/// 增量变更分发容器：按 Host 归属将路径增量归类到全局/精确/通配桶分片表。
struct DeltaTables<T> {
    global: ShardDeltaMap<T>,
    exact: HostShardDeltaMap<T>,
    wildcard: HostShardDeltaMap<T>,
}

impl<T> DeltaTables<T> {
    fn new() -> Self {
        Self {
            global: HashMap::new(),
            exact: HashMap::new(),
            wildcard: HashMap::new(),
        }
    }

    fn push(&mut self, targets: &BucketTargets, pattern: &str, delta: PatternDelta<T>) {
        let shard_key = shard_key_for_segments(pattern);
        if targets.is_global {
            self.global.entry(shard_key).or_default().push(delta);
            return;
        }
        for host in &targets.exact {
            self.exact
                .entry(host.clone())
                .or_default()
                .entry(shard_key)
                .or_default()
                .push(delta.clone());
        }
        for suffix in &targets.wildcard {
            self.wildcard
                .entry(suffix.clone())
                .or_default()
                .entry(shard_key)
                .or_default()
                .push(delta.clone());
        }
    }
}

fn apply_ops_to_paths<T>(paths: &mut PathBuilderMap<T>, ops: Vec<PatternDelta<T>>) {
    // 先按旧条目移除再追加新条目，避免同路由同路径更新被后删误抹掉
    for op in &ops {
        if let PatternDelta::Remove { pattern, route_id } = op
            && let Some(routes) = paths.get_mut(pattern)
        {
            routes.retain(|entry| entry.route.id != *route_id);
            if routes.is_empty() {
                paths.remove(pattern);
            }
        }
    }
    for op in ops {
        if let PatternDelta::Insert { pattern, entry } = op {
            let routes = paths.entry(pattern).or_default();
            routes.retain(|existing| existing.route.id != entry.route.id);
            routes.push(entry);
        }
    }
}

fn recompute_sharded_min_order<T>(
    unprefixed: Option<&Arc<LeafBucket<T>>>,
    seg1_shards: &[Option<Arc<LeafBucket<T>>>],
    seg2_shards: &[Option<Arc<LeafBucket<T>>>],
) -> i32 {
    let mut min_order = i32::MAX;
    if let Some(leaf) = unprefixed {
        min_order = min_order.min(leaf.min_order);
    }
    for leaf in iter_shard_leaves(seg1_shards) {
        min_order = min_order.min(leaf.min_order);
    }
    for leaf in iter_shard_leaves(seg2_shards) {
        min_order = min_order.min(leaf.min_order);
    }
    min_order
}

/// 将叶子分片内的路径索引展开到可变构建表中，供增量变更原地应用。
fn copy_leaf_paths<T>(leaf: &LeafBucket<T>, out: &mut PathBuilderMap<T>) {
    for (pattern, chain) in leaf.path_entries.iter() {
        out.insert(Arc::clone(pattern), chain.routes.to_vec());
    }
}

/// 向定长分片表写入或删除单个分片叶子。
fn set_shard<T>(
    shards: &mut [Option<Arc<LeafBucket<T>>>],
    idx: u16,
    leaf: Option<Arc<LeafBucket<T>>>,
) {
    if let Some(slot) = shards.get_mut(usize::from(idx)) {
        *slot = leaf;
    }
}

fn apply_deltas_to_empty_bucket<T>(deltas: ShardDeltaMap<T>) -> Arc<HostBucket<T>> {
    let mut paths: PathBuilderMap<T> = HashMap::new();
    for (_, ops) in deltas {
        apply_ops_to_paths(&mut paths, ops);
    }
    Arc::new(build_host_bucket(paths))
}

/// 紧凑桶增量：路径数受阈值限制，展开全部叶子路径后整体重分桶。
fn apply_deltas_to_compact_bucket<T>(
    leaves: &[Arc<LeafBucket<T>>],
    deltas: ShardDeltaMap<T>,
) -> Arc<HostBucket<T>> {
    let total_paths: usize = leaves.iter().map(|leaf| leaf.path_entries.len()).sum();
    let mut paths: PathBuilderMap<T> = HashMap::with_capacity(total_paths);
    for leaf in leaves.iter() {
        copy_leaf_paths(leaf, &mut paths);
    }
    for (_, ops) in deltas {
        apply_ops_to_paths(&mut paths, ops);
    }
    Arc::new(build_host_bucket(paths))
}

/// 分片桶增量：仅重建命中的 `(前缀层级, 分片)` 叶子，其余分片通过 `Arc::clone` 复用。
fn apply_deltas_to_sharded_bucket<T>(
    base_unprefixed: &Option<Arc<LeafBucket<T>>>,
    base_seg1: &ShardTable<T>,
    base_seg2: &ShardTable<T>,
    deltas: ShardDeltaMap<T>,
) -> Arc<HostBucket<T>> {
    let mut unprefixed = base_unprefixed.clone();
    let mut seg1_shards = base_seg1.clone();
    let mut seg2_shards = base_seg2.clone();

    for (shard_key, ops) in deltas {
        let existing_leaf = match shard_key {
            BucketShardKey::Unprefixed => base_unprefixed.as_ref(),
            BucketShardKey::Prefix1(idx) => {
                base_seg1.get(usize::from(idx)).and_then(Option::as_ref)
            }
            BucketShardKey::Prefix2(idx) => {
                base_seg2.get(usize::from(idx)).and_then(Option::as_ref)
            }
        };
        let mut paths: PathBuilderMap<T> =
            HashMap::with_capacity(existing_leaf.map_or(0, |leaf| leaf.path_entries.len()));
        if let Some(leaf) = existing_leaf {
            copy_leaf_paths(leaf, &mut paths);
        }

        apply_ops_to_paths(&mut paths, ops);

        let new_leaf = (!paths.is_empty()).then(|| Arc::new(build_leaf_bucket(paths)));
        match shard_key {
            BucketShardKey::Unprefixed => unprefixed = new_leaf,
            BucketShardKey::Prefix1(idx) => set_shard(&mut seg1_shards, idx, new_leaf),
            BucketShardKey::Prefix2(idx) => set_shard(&mut seg2_shards, idx, new_leaf),
        }
    }

    if unprefixed.is_none()
        && shard_table_is_empty(&seg1_shards)
        && shard_table_is_empty(&seg2_shards)
    {
        return Arc::new(HostBucket::Empty);
    }

    let total_paths = unprefixed
        .as_ref()
        .map_or(0, |leaf| leaf.path_entries.len())
        + iter_shard_leaves(&seg1_shards)
            .map(|leaf| leaf.path_entries.len())
            .sum::<usize>()
        + iter_shard_leaves(&seg2_shards)
            .map(|leaf| leaf.path_entries.len())
            .sum::<usize>();
    if total_paths <= COMPACT_BUCKET_PATH_THRESHOLD {
        let mut paths: PathBuilderMap<T> = HashMap::with_capacity(total_paths);
        if let Some(leaf) = unprefixed.as_ref() {
            copy_leaf_paths(leaf, &mut paths);
        }
        for leaf in iter_shard_leaves(&seg1_shards) {
            copy_leaf_paths(leaf, &mut paths);
        }
        for leaf in iter_shard_leaves(&seg2_shards) {
            copy_leaf_paths(leaf, &mut paths);
        }
        return Arc::new(build_host_bucket(paths));
    }

    let min_order = recompute_sharded_min_order(unprefixed.as_ref(), &seg1_shards, &seg2_shards);
    Arc::new(HostBucket::Sharded {
        unprefixed,
        seg1_shards,
        seg2_shards,
        min_order,
    })
}

fn apply_host_bucket_deltas<T>(
    base: &Arc<HostBucket<T>>,
    deltas: ShardDeltaMap<T>,
) -> Arc<HostBucket<T>> {
    if deltas.is_empty() {
        return base.clone();
    }

    match base.as_ref() {
        HostBucket::Empty => apply_deltas_to_empty_bucket(deltas),
        HostBucket::Compact { leaves, .. } => apply_deltas_to_compact_bucket(leaves, deltas),
        HostBucket::Sharded {
            unprefixed,
            seg1_shards,
            seg2_shards,
            ..
        } => apply_deltas_to_sharded_bucket(unprefixed, seg1_shards, seg2_shards, deltas),
    }
}

fn rebuild_host_bucket_map<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    deltas_by_host: HostShardDeltaMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    if deltas_by_host.is_empty() {
        return base.clone();
    }
    let mut buckets = base.clone();
    let empty_bucket = Arc::new(HostBucket::Empty);
    for (host, deltas) in deltas_by_host {
        let updated = match buckets.get(&host) {
            Some(existing) => apply_host_bucket_deltas(existing, deltas),
            None => apply_host_bucket_deltas(&empty_bucket, deltas),
        };
        if updated.is_empty() {
            buckets.remove(&host);
        } else {
            buckets.insert(host, updated);
        }
    }
    buckets
}
