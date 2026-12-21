use std::collections::HashMap;
use std::sync::Arc;

use matchit::Router as MatchitRouter;

use super::chain::RouteChain;
use super::fallback::FallbackEntry;
use super::path::non_empty_segments;

pub(crate) const SEG1_SHARDS: usize = 256;
pub(crate) const SEG2_SHARDS: usize = 1024;
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;
const FNV_SEGMENT_SEPARATOR: u64 = 0xff;

/// 紧凑定长分片索引表：以 FNV-1a 取模后的 `0..SEG*_SHARDS` 直接数组下标访问，
/// 彻底消除 `Sharded` 模式热路径的 SipHash `HashMap` 探针开销。
pub(crate) type ShardTable<T> = Box<[Option<Arc<LeafBucket<T>>>]>;

/// 构造指定槽数的空分片表。
pub(crate) fn new_shard_table<T>(len: usize) -> ShardTable<T> {
    (0..len)
        .map(|_| None)
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// 判断分片表是否所有槽位均为空。
pub(crate) fn shard_table_is_empty<T>(table: &[Option<Arc<LeafBucket<T>>>]) -> bool {
    table.iter().all(Option::is_none)
}

/// 迭代分片表内所有非空叶子分片。
pub(crate) fn iter_shard_leaves<T>(
    table: &[Option<Arc<LeafBucket<T>>>],
) -> impl Iterator<Item = &Arc<LeafBucket<T>>> {
    table.iter().filter_map(Option::as_ref)
}

/// 叶子分片内路径模式到候选路由链的索引映射。
pub(crate) type PathEntriesMap<T> = HashMap<Arc<str>, RouteChain<T>>;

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
        seg1_shards: ShardTable<T>,
        seg2_shards: ShardTable<T>,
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
            } => {
                unprefixed.is_none()
                    && shard_table_is_empty(seg1_shards)
                    && shard_table_is_empty(seg2_shards)
            }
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
                BucketShardKey::Prefix1(idx) => {
                    seg1_shards.get(usize::from(idx)).and_then(Option::as_deref)
                }
                BucketShardKey::Prefix2(idx) => {
                    seg2_shards.get(usize::from(idx)).and_then(Option::as_deref)
                }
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
                    .chain(iter_shard_leaves(seg1_shards).map(Arc::as_ref))
                    .chain(iter_shard_leaves(seg2_shards).map(Arc::as_ref)),
            ),
        }
    }
}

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
fn shard_index(hash: u64, shard_count: usize) -> u16 {
    (hash as usize % shard_count) as u16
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
