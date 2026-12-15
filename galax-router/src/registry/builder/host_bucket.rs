use std::collections::HashMap;
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use super::super::RouteEntry;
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

/// 从已格式化的路由路径计算前两段静态前缀分片键。
///
/// 遇到参数 `{...}` 或通配符 `*` 即终止静态前缀提取。
#[inline]
pub(crate) fn shard_key_for_segments(path: &str) -> BucketShardKey {
    let mut segs = non_empty_segments(path);
    let Some(s1) = segs.next() else {
        return BucketShardKey::Unprefixed;
    };
    if !is_static_segment(s1) {
        return BucketShardKey::Unprefixed;
    }
    match segs.next() {
        Some(s2) if is_static_segment(s2) => {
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

/// 排序后的路径模式与其候选路由条目列表。
type SortedPathEntries<T> = Vec<(Arc<str>, Vec<Arc<RouteEntry<T>>>)>;

/// 按 catch-all 模式靠后、路径字典序排序待插入条目，保证冲突判定确定性。
fn sorted_path_entries<T>(path_to_routes: PathBuilderMap<T>) -> SortedPathEntries<T> {
    let mut entries: Vec<_> = path_to_routes.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| {
        split_catch_all_pattern(a)
            .is_some()
            .cmp(&split_catch_all_pattern(b).is_some())
            .then_with(|| a.as_ref().cmp(b.as_ref()))
    });
    entries
}

/// 为 catch-all 路由补充裸前缀匹配；裸前缀插入冲突时转入回退链兜底。
fn insert_catch_all_bare_prefixes<T>(
    router: &mut MatchitRouter<RouteChain<T>>,
    fallbacks: &mut Vec<FallbackEntry<T>>,
    path: &Arc<str>,
    chain: &RouteChain<T>,
) {
    let Some(bare) = catch_all_bare_prefix(path) else {
        return;
    };
    let candidates = if bare == "/" {
        vec![bare]
    } else {
        let with_slash = format!("{bare}/");
        vec![bare, with_slash]
    };
    for bare_path in candidates {
        if router.insert(&bare_path, chain.clone()).is_err()
            && !fallbacks
                .iter()
                .any(|f| f.pattern.as_ref() == path.as_ref())
        {
            fallbacks.push(FallbackEntry {
                pattern: Arc::clone(path),
                first_segment: extract_static_first_segment(path),
                chain: chain.clone(),
            });
        }
    }
}

/// 构建单个分片叶子桶 [`LeafBucket<T>`]（将切片路由链冻结为 `Arc<[Arc<RouteEntry<T>>]>` 跨 tree/fallback/索引共享）。
pub(super) fn build_leaf_bucket<T>(path_to_routes: PathBuilderMap<T>) -> LeafBucket<T> {
    let mut router = MatchitRouter::new();
    let mut fallbacks: Vec<FallbackEntry<T>> = Vec::new();
    let sorted_entries = sorted_path_entries(path_to_routes);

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
            Ok(()) => insert_catch_all_bare_prefixes(&mut router, &mut fallbacks, &path, &chain),
            Err(_) => {
                log::warn!(
                    "路径 [{}] 与已注册路由冲突,转入回退匹配链(order 竞争)",
                    path
                );
                fallbacks.push(FallbackEntry {
                    first_segment: extract_static_first_segment(&path),
                    pattern: path,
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

/// 按静态前缀层级分组后的路径集合，供紧凑与分片两种桶布局共用。
struct ShardGroups<T> {
    unprefixed: PathBuilderMap<T>,
    seg1: HashMap<u16, PathBuilderMap<T>>,
    seg2: HashMap<u16, PathBuilderMap<T>>,
}

fn group_paths_by_shard<T>(path_to_routes: PathBuilderMap<T>) -> ShardGroups<T> {
    let mut groups = ShardGroups {
        unprefixed: HashMap::new(),
        seg1: HashMap::new(),
        seg2: HashMap::new(),
    };
    for (path, routes) in path_to_routes {
        match shard_key_for_segments(&path) {
            BucketShardKey::Unprefixed => {
                groups.unprefixed.insert(path, routes);
            }
            BucketShardKey::Prefix1(idx) => {
                groups.seg1.entry(idx).or_default().insert(path, routes);
            }
            BucketShardKey::Prefix2(idx) => {
                groups.seg2.entry(idx).or_default().insert(path, routes);
            }
        }
    }
    groups
}

/// 折叠前缀层级为最多 3 个叶子分片（免分片紧凑布局）。
fn build_compact_bucket<T>(groups: ShardGroups<T>) -> HostBucket<T> {
    let ShardGroups {
        unprefixed,
        seg1,
        seg2,
    } = groups;
    let mut seg1_map: PathBuilderMap<T> = HashMap::new();
    for (_, map) in seg1 {
        seg1_map.extend(map);
    }
    let mut seg2_map: PathBuilderMap<T> = HashMap::new();
    for (_, map) in seg2 {
        seg2_map.extend(map);
    }

    let mut leaves: Vec<Arc<LeafBucket<T>>> = Vec::with_capacity(3);
    let mut min_order = i32::MAX;
    for map in [seg2_map, seg1_map, unprefixed] {
        if !map.is_empty() {
            let leaf = Arc::new(build_leaf_bucket(map));
            min_order = min_order.min(leaf.min_order);
            leaves.push(leaf);
        }
    }
    if leaves.is_empty() {
        HostBucket::Empty
    } else {
        HostBucket::Compact {
            leaves: leaves.into_boxed_slice(),
            min_order,
        }
    }
}

/// 按前两段静态前缀哈希分片构建大规模桶布局。
fn build_sharded_bucket<T>(groups: ShardGroups<T>) -> HostBucket<T> {
    let ShardGroups {
        unprefixed: unprefixed_map,
        seg1: seg1_maps,
        seg2: seg2_maps,
    } = groups;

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

/// 根据唯一路径数量自适应构建 `Compact`（免分片）或 `Sharded`（前两段分片）单域桶。
pub(super) fn build_host_bucket<T>(path_to_routes: PathBuilderMap<T>) -> HostBucket<T> {
    if path_to_routes.is_empty() {
        return HostBucket::Empty;
    }
    let use_compact = path_to_routes.len() <= COMPACT_BUCKET_PATH_THRESHOLD;
    let groups = group_paths_by_shard(path_to_routes);
    if use_compact {
        build_compact_bucket(groups)
    } else {
        build_sharded_bucket(groups)
    }
}
