use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use galax_model::RouteDefinition;

use super::host_bucket::build_leaf_bucket;
use super::*;

/// 增量路由重建所需的现有索引与变更集合。
pub(crate) struct IncrementalReindexParams<'a, T> {
    pub(crate) entries: &'a HashMap<Arc<str>, Arc<RouteEntry<T>>>,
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

/// 仅对受变更路由命中的 `(HostBucket, BucketShardKey)` 叶子分片执行局部重建，
/// 未命中分片直接通过 `Arc::clone` 复用。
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
        upserts,
        removals,
    } = params;

    let mut entries = base_entries.clone();
    let mut removed_entries: Vec<Arc<RouteEntry<T>>> = Vec::with_capacity(removals.len());
    let mut inserted_entries = Vec::with_capacity(upserts.len());

    for id in removals {
        if let Some(old_entry) = entries.remove(id.as_str()) {
            removed_entries.push(old_entry);
        }
    }
    for definition in upserts {
        let route = Arc::new(Route::from(definition));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let data = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.to_string(),
            source,
        })?;
        let route_id = Arc::clone(&route.id);
        let new_entry = Arc::new(RouteEntry { route, data });
        if let Some(old_entry) = entries.insert(route_id, new_entry.clone()) {
            removed_entries.push(old_entry);
        }
        inserted_entries.push((new_entry, formatted_patterns));
    }

    let mut global_deltas: ShardDeltaMap<T> = HashMap::new();
    let mut exact_deltas: HostShardDeltaMap<T> = HashMap::new();
    let mut wildcard_deltas: HostShardDeltaMap<T> = HashMap::new();

    for old_entry in &removed_entries {
        let targets = collect_route_bucket_targets(&old_entry.route);
        for pattern in formatted_route_patterns(&old_entry.route) {
            let delta = PatternDelta::Remove {
                pattern: pattern.clone(),
                route_id: old_entry.route.id.clone(),
            };
            push_delta(
                &targets,
                &pattern,
                delta,
                &mut global_deltas,
                &mut exact_deltas,
                &mut wildcard_deltas,
            );
        }
    }
    for (entry, patterns) in &inserted_entries {
        let targets = collect_route_bucket_targets(&entry.route);
        for pattern in patterns {
            let delta = PatternDelta::Insert {
                pattern: pattern.clone(),
                entry: entry.clone(),
            };
            push_delta(
                &targets,
                pattern,
                delta,
                &mut global_deltas,
                &mut exact_deltas,
                &mut wildcard_deltas,
            );
        }
    }

    let global_bucket = apply_host_bucket_deltas(base_global, global_deltas);
    let exact_buckets = rebuild_host_bucket_map(base_exact, exact_deltas);
    let wildcard_buckets = rebuild_host_bucket_map(base_wildcard, wildcard_deltas);

    Ok(BuiltBuckets {
        entries,
        exact_buckets,
        wildcard_buckets,
        global_bucket,
    })
}

fn push_delta<T>(
    targets: &BucketTargets,
    pattern: &str,
    delta: PatternDelta<T>,
    global_deltas: &mut ShardDeltaMap<T>,
    exact_deltas: &mut HostShardDeltaMap<T>,
    wildcard_deltas: &mut HostShardDeltaMap<T>,
) {
    let shard_key = shard_key_for_segments(pattern, false);
    if targets.is_global {
        global_deltas.entry(shard_key).or_default().push(delta);
        return;
    }
    for host in &targets.exact {
        exact_deltas
            .entry(host.clone())
            .or_default()
            .entry(shard_key)
            .or_default()
            .push(delta.clone());
    }
    for suffix in &targets.wildcard {
        wildcard_deltas
            .entry(suffix.clone())
            .or_default()
            .entry(shard_key)
            .or_default()
            .push(delta.clone());
    }
}

fn apply_host_bucket_deltas<T>(
    base: &Arc<HostBucket<T>>,
    deltas: ShardDeltaMap<T>,
) -> Arc<HostBucket<T>> {
    if deltas.is_empty() {
        return base.clone();
    }
    let mut unprefixed = base.unprefixed.clone();
    let mut seg1_shards = base.seg1_shards.clone();
    let mut seg2_shards = base.seg2_shards.clone();

    for (shard_key, ops) in deltas {
        let existing_leaf = base.leaf_by_key(shard_key);
        let mut paths: PathBuilderMap<T> = existing_leaf
            .map(|leaf| {
                leaf.path_entries
                    .iter()
                    .map(|(k, chain)| (Arc::clone(k), chain.routes.to_vec()))
                    .collect()
            })
            .unwrap_or_default();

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

        let new_leaf = (!paths.is_empty()).then(|| Arc::new(build_leaf_bucket(paths)));
        match shard_key {
            BucketShardKey::Unprefixed => unprefixed = new_leaf,
            BucketShardKey::Prefix1(idx) => {
                if let Some(leaf) = new_leaf {
                    seg1_shards.insert(idx, leaf);
                } else {
                    seg1_shards.remove(&idx);
                }
            }
            BucketShardKey::Prefix2(idx) => {
                if let Some(leaf) = new_leaf {
                    seg2_shards.insert(idx, leaf);
                } else {
                    seg2_shards.remove(&idx);
                }
            }
        }
    }

    let mut rebuilt = HostBucket {
        unprefixed,
        seg1_shards,
        seg2_shards,
        min_order: i32::MAX,
    };
    rebuilt.recompute_min_order();
    Arc::new(rebuilt)
}

fn rebuild_host_bucket_map<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    deltas_by_host: HostShardDeltaMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    if deltas_by_host.is_empty() {
        return base.clone();
    }
    let mut buckets = base.clone();
    for (host, deltas) in deltas_by_host {
        let updated = match buckets.get(&host) {
            Some(existing) => apply_host_bucket_deltas(existing, deltas),
            None => apply_host_bucket_deltas(
                &Arc::new(HostBucket {
                    unprefixed: None,
                    seg1_shards: HashMap::new(),
                    seg2_shards: HashMap::new(),
                    min_order: i32::MAX,
                }),
                deltas,
            ),
        };
        if updated.is_empty() {
            buckets.remove(&host);
        } else {
            buckets.insert(host, updated);
        }
    }
    buckets
}

fn formatted_route_patterns(route: &Route) -> Vec<Arc<str>> {
    let mut seen = HashSet::new();
    route
        .predicates
        .path
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|pattern| Arc::<str>::from(format_matchit_path(pattern)))
        .filter(|pattern| seen.insert(Arc::clone(pattern)))
        .collect()
}
