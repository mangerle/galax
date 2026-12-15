use std::collections::HashMap;
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use super::super::fallback::{
    FallbackEntry, RouteChain, catch_all_bare_prefix, extract_static_first_segment,
    split_catch_all_pattern,
};
use super::super::path_util::non_empty_segments;
use super::{
    BucketShardKey, COMPACT_BUCKET_PATH_THRESHOLD, HostBucket, LeafBucket, PathBuilderMap,
    PathEntriesMap,
};

const SEG1_SHARDS: u16 = 256;
const SEG2_SHARDS: u16 = 1024;
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;
const FNV_SEGMENT_SEPARATOR: u64 = 0xff;

#[inline]
fn fnv1a_segment(mut hash: u64, seg: &str) -> u64 {
    for byte in seg.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[inline]
fn fnv1a_first_segment(s1: &str) -> u64 {
    fnv1a_segment(FNV_OFFSET_BASIS, s1)
}

#[inline]
fn fnv1a_second_segment(first_hash: u64, s2: &str) -> u64 {
    fnv1a_segment(first_hash ^ FNV_SEGMENT_SEPARATOR, s2)
}

#[inline]
fn shard_index(hash: u64, shard_count: u16) -> u16 {
    (hash as u16) % shard_count
}

/// 判断路径段是否为字面静态段（不包含参数花括号或通配星号）。
#[inline]
fn is_static_segment(seg: &str) -> bool {
    !seg.contains('{') && !seg.contains('*')
}

/// 从已格式化的路由路径或请求路径中计算前两段静态前缀分片键。
///
/// 当 `literal_request` 为 `true` 时将所有非空段视为字面量（请求匹配路径）；
/// 为 `false` 时遇到参数 `{...}` 或 `*` 即终止静态前缀提取（路由模式路径）。
#[inline]
pub(crate) fn shard_key_for_segments(path: &str, literal_request: bool) -> BucketShardKey {
    let mut segs = non_empty_segments(path);
    let Some(s1) = segs.next() else {
        return BucketShardKey::Unprefixed;
    };
    if !literal_request && !is_static_segment(s1) {
        return BucketShardKey::Unprefixed;
    }
    match segs.next() {
        Some(s2) if literal_request || is_static_segment(s2) => {
            let h1 = fnv1a_first_segment(s1);
            let h2 = fnv1a_second_segment(h1, s2);
            BucketShardKey::Prefix2(shard_index(h2, SEG2_SHARDS))
        }
        _ => BucketShardKey::Prefix1(shard_index(fnv1a_first_segment(s1), SEG1_SHARDS)),
    }
}

/// 在请求路径存在 2 段静态前缀时返回可能命中它的各级分片键（高特异 -> 低特异顺序）。
#[inline]
pub(crate) fn request_lookup_shards(path: &str) -> [Option<BucketShardKey>; 3] {
    let mut segs = non_empty_segments(path);
    match (segs.next(), segs.next()) {
        (Some(s1), Some(s2)) => {
            let h1 = fnv1a_first_segment(s1);
            let h2 = fnv1a_second_segment(h1, s2);
            [
                Some(BucketShardKey::Prefix2(shard_index(h2, SEG2_SHARDS))),
                Some(BucketShardKey::Prefix1(shard_index(h1, SEG1_SHARDS))),
                Some(BucketShardKey::Unprefixed),
            ]
        }
        (Some(s1), None) => {
            let h1 = fnv1a_first_segment(s1);
            [
                Some(BucketShardKey::Prefix1(shard_index(h1, SEG1_SHARDS))),
                Some(BucketShardKey::Unprefixed),
                None,
            ]
        }
        _ => [Some(BucketShardKey::Unprefixed), None, None],
    }
}

/// 构建单个分片叶子桶 [`LeafBucket<T>`]（将切片路由链冻结为 `Arc<[Arc<RouteEntry<T>>]>` 跨 tree/fallback/索引共享）。
pub(super) fn build_leaf_bucket<T>(mut path_to_routes: PathBuilderMap<T>) -> LeafBucket<T> {
    let mut router = MatchitRouter::new();
    let mut fallbacks: Vec<FallbackEntry<T>> = Vec::new();
    let mut sorted_entries: Vec<_> = path_to_routes.drain().collect();
    sorted_entries.sort_by(|(a, _), (b, _)| {
        split_catch_all_pattern(a)
            .is_some()
            .cmp(&split_catch_all_pattern(b).is_some())
            .then_with(|| a.as_ref().cmp(b.as_ref()))
    });

    let mut frozen_paths: PathEntriesMap<T> = HashMap::with_capacity(sorted_entries.len());
    let mut min_order = i32::MAX;
    for (path, mut chain_routes) in sorted_entries {
        chain_routes.sort_by_key(|e| e.route.order);
        if let Some(first) = chain_routes.first() {
            min_order = min_order.min(first.route.order);
        }
        let chain = RouteChain {
            routes: Arc::from(chain_routes),
        };
        frozen_paths.insert(Arc::clone(&path), chain.clone());

        match router.insert(path.as_ref(), chain.clone()) {
            Ok(()) => {
                if let Some(bare) = catch_all_bare_prefix(&path) {
                    let candidates = if bare == "/" {
                        vec![bare]
                    } else {
                        let with_slash = format!("{bare}/");
                        vec![bare, with_slash]
                    };
                    for bare_path in candidates {
                        if router.insert(&bare_path, chain.clone()).is_err() {
                            let duplicate = fallbacks.iter().any(|f| {
                                f.paths.len() == 1
                                    && f.paths
                                        .first()
                                        .is_some_and(|(p, _)| p.as_ref() == path.as_ref())
                            });
                            if !duplicate {
                                let first_seg = extract_static_first_segment(&path);
                                fallbacks.push(FallbackEntry {
                                    paths: vec![(Arc::clone(&path), first_seg)],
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
                    paths: vec![(path, first_seg)],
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

    LeafBucket {
        router,
        fallbacks,
        min_order,
        path_entries: Arc::new(frozen_paths),
    }
}

/// 根据唯一路径数量自适应构建 `Compact`（免分片）或 `Sharded`（前两段分片）单域桶。
pub(super) fn build_host_bucket<T>(path_to_routes: PathBuilderMap<T>) -> HostBucket<T> {
    if path_to_routes.is_empty() {
        return HostBucket::Empty;
    }

    if path_to_routes.len() <= COMPACT_BUCKET_PATH_THRESHOLD {
        let mut unprefixed_map: PathBuilderMap<T> = HashMap::new();
        let mut seg1_map: PathBuilderMap<T> = HashMap::new();
        let mut seg2_map: PathBuilderMap<T> = HashMap::new();

        for (path, routes) in path_to_routes {
            match shard_key_for_segments(&path, false) {
                BucketShardKey::Unprefixed => {
                    unprefixed_map.insert(path, routes);
                }
                BucketShardKey::Prefix1(_) => {
                    seg1_map.insert(path, routes);
                }
                BucketShardKey::Prefix2(_) => {
                    seg2_map.insert(path, routes);
                }
            }
        }

        let mut leaves: Vec<Arc<LeafBucket<T>>> = Vec::with_capacity(3);
        let mut min_order = i32::MAX;
        for map in [seg2_map, seg1_map, unprefixed_map] {
            if !map.is_empty() {
                let leaf = Arc::new(build_leaf_bucket(map));
                min_order = min_order.min(leaf.min_order);
                leaves.push(leaf);
            }
        }
        return if leaves.is_empty() {
            HostBucket::Empty
        } else {
            HostBucket::Compact {
                leaves: leaves.into_boxed_slice(),
                min_order,
            }
        };
    }

    let mut unprefixed_map: PathBuilderMap<T> = HashMap::new();
    let mut seg1_maps: HashMap<u16, PathBuilderMap<T>> = HashMap::new();
    let mut seg2_maps: HashMap<u16, PathBuilderMap<T>> = HashMap::new();

    for (path, routes) in path_to_routes {
        match shard_key_for_segments(&path, false) {
            BucketShardKey::Unprefixed => {
                unprefixed_map.insert(path, routes);
            }
            BucketShardKey::Prefix1(idx) => {
                seg1_maps.entry(idx).or_default().insert(path, routes);
            }
            BucketShardKey::Prefix2(idx) => {
                seg2_maps.entry(idx).or_default().insert(path, routes);
            }
        }
    }

    let mut min_order = i32::MAX;
    let unprefixed = (!unprefixed_map.is_empty()).then(|| {
        let leaf = Arc::new(build_leaf_bucket(unprefixed_map));
        min_order = min_order.min(leaf.min_order);
        leaf
    });
    let seg1_shards = seg1_maps
        .into_iter()
        .map(|(k, map)| {
            let leaf = Arc::new(build_leaf_bucket(map));
            min_order = min_order.min(leaf.min_order);
            (k, leaf)
        })
        .collect();
    let seg2_shards = seg2_maps
        .into_iter()
        .map(|(k, map)| {
            let leaf = Arc::new(build_leaf_bucket(map));
            min_order = min_order.min(leaf.min_order);
            (k, leaf)
        })
        .collect();

    HostBucket::Sharded {
        unprefixed,
        seg1_shards,
        seg2_shards,
        min_order,
    }
}
