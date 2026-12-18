use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;

use crate::node::LbNode;
use crate::rng;

use super::selector::{compare_weighted_load, fnv1a_hash, rand_usize};

/// 零堆分配的候选下标集合过滤器。
///
/// 全量路径直接用 `All(len)` 表达，插件过滤路径使用下标切片或 128 位栈上位图，
/// 统一由选点算法按需枚举候选，不再为不同候选来源维护重复策略实现。
pub(super) enum IndexFilter<'a> {
    All(usize),
    Bitmask128(u128),
    /// 严格升序候选下标：用于 O(log N) 命中判断与 O(1) 秩选点。
    SliceSorted(&'a [usize]),
    Slice(&'a [usize]),
}

impl IndexFilter<'_> {
    #[inline]
    pub(super) fn contains(&self, idx: usize) -> bool {
        match self {
            Self::All(len) => idx < *len,
            Self::Bitmask128(mask) => idx < 128 && (*mask & (1u128 << idx)) != 0,
            Self::SliceSorted(indices) => indices.binary_search(&idx).is_ok(),
            Self::Slice(indices) => indices.contains(&idx),
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::All(len) => *len,
            Self::Bitmask128(mask) => mask.count_ones() as usize,
            Self::SliceSorted(indices) | Self::Slice(indices) => indices.len(),
        }
    }

    #[inline]
    pub(super) fn nth(&self, mut rank: usize) -> Option<usize> {
        match self {
            Self::All(len) => (rank < *len).then_some(rank),
            Self::Bitmask128(mask) => {
                let mut remaining = *mask;
                while remaining != 0 {
                    let idx = remaining.trailing_zeros() as usize;
                    if rank == 0 {
                        return Some(idx);
                    }
                    rank -= 1;
                    remaining &= remaining - 1;
                }
                None
            }
            Self::SliceSorted(indices) | Self::Slice(indices) => indices.get(rank).copied(),
        }
    }

    #[inline]
    pub(super) fn for_each(&self, mut f: impl FnMut(usize)) {
        match self {
            Self::All(len) => {
                for idx in 0..*len {
                    f(idx);
                }
            }
            Self::Bitmask128(mask) => {
                let mut remaining = *mask;
                while remaining != 0 {
                    let idx = remaining.trailing_zeros() as usize;
                    f(idx);
                    remaining &= remaining - 1;
                }
            }
            Self::SliceSorted(indices) | Self::Slice(indices) => {
                for &idx in *indices {
                    f(idx);
                }
            }
        }
    }
}

/// 在当前候选集合中均匀随机选点（无有效节点时返回 `None`）。
pub(super) fn choose_random_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let count = filter.len();
    if count == 0 {
        return None;
    }
    let pick = rand_usize(count);
    filter.nth(pick).and_then(|idx| nodes.get(idx)).cloned()
}

/// 基于全量前缀和快照的加权随机快速路径（`O(log N)` 二分）。
pub(super) fn choose_weighted_random_precomputed(
    nodes: &[Arc<LbNode>],
    prefix_sums: &[u64],
    total_weight: u64,
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    if total_weight == 0 || prefix_sums.is_empty() {
        return choose_random_by_filter(nodes, filter);
    }
    let target = rng::fast_random(total_weight);
    let idx = prefix_sums.partition_point(|&sum| sum <= target);
    nodes.get(idx).cloned()
}

/// 过滤候选集合上的加权随机选点（两遍扫描，无需临时前缀和分配）。
pub(super) fn choose_weighted_random_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let mut total: u64 = 0;
    let mut valid_count = 0usize;
    filter.for_each(|idx| {
        if let Some(node) = nodes.get(idx) {
            total = total.saturating_add(node.instance.weight as u64);
            valid_count += 1;
        }
    });
    if valid_count == 0 {
        return None;
    }
    if total == 0 {
        let pick = rand_usize(valid_count);
        return filter.nth(pick).and_then(|idx| nodes.get(idx)).cloned();
    }
    let target = rng::fast_random(total);
    let mut acc: u64 = 0;
    let mut last_valid = None;
    let mut selected = None;
    filter.for_each(|idx| {
        if selected.is_none()
            && let Some(node) = nodes.get(idx)
        {
            last_valid = Some(node);
            acc = acc.saturating_add(node.instance.weight as u64);
            if acc > target {
                selected = Some(node);
            }
        }
    });
    selected.or(last_valid).cloned()
}

/// 过滤候选集合上的最少加权负载选点。
///
/// 零在途连接且正权重节点之间按蓄水池抽签消除顺序偏置；每个候选只处理一次，
/// 首节点在初始化后直接返回，不会重复参与抽签计数。
pub(super) fn choose_least_connections_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let mut best_node: Option<&Arc<LbNode>> = None;
    let mut best_conns = 0usize;
    let mut best_weight = 0u32;
    let mut zero_tie_count = 0usize;

    filter.for_each(|idx| {
        let Some(node) = nodes.get(idx) else {
            return;
        };
        let conns = node.active_conns();
        let weight = node.instance.weight;
        if best_node.is_none() {
            best_node = Some(node);
            best_conns = conns;
            best_weight = weight;
            zero_tie_count = usize::from(conns == 0 && weight > 0);
            return;
        }
        let ord = compare_weighted_load(conns, weight, best_conns, best_weight);
        if ord == CmpOrdering::Less {
            best_node = Some(node);
            best_conns = conns;
            best_weight = weight;
            zero_tie_count = usize::from(conns == 0 && weight > 0);
        } else if ord == CmpOrdering::Equal && conns == 0 && weight > 0 && best_conns == 0 {
            zero_tie_count = zero_tie_count.saturating_add(1);
            if rand_usize(zero_tie_count) == 0 {
                best_node = Some(node);
                best_weight = weight;
            }
        }
    });
    best_node.cloned()
}

/// 过滤候选集合上的 P2C（随机二选一比较加权负载）选点。
pub(super) fn choose_p2c_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let len = filter.len();
    if len == 0 {
        return None;
    }
    if len == 1 {
        return filter.nth(0).and_then(|idx| nodes.get(idx)).cloned();
    }
    let pos_a = rand_usize(len);
    let mut pos_b = rand_usize(len - 1);
    if pos_b >= pos_a {
        pos_b += 1;
    }
    let a = nodes.get(filter.nth(pos_a)?)?;
    let b = nodes.get(filter.nth(pos_b)?)?;
    let ord = compare_weighted_load(
        a.active_conns(),
        a.instance.weight,
        b.active_conns(),
        b.instance.weight,
    );
    let chosen = match ord {
        CmpOrdering::Less => a,
        CmpOrdering::Greater => b,
        CmpOrdering::Equal => {
            if rand_usize(2) == 0 {
                a
            } else {
                b
            }
        }
    };
    Some(chosen.clone())
}

/// 过滤候选集合上的一致性哈希选点：从虚拟节点环的 key 落点顺时针寻找候选成员，
/// 无 key 或环内无候选时回退为候选集合均匀随机。
pub(super) fn choose_consistent_hash_by_filter(
    nodes: &[Arc<LbNode>],
    ring: &[(u64, usize)],
    filter: &IndexFilter<'_>,
    key: Option<&[u8]>,
) -> Option<Arc<LbNode>> {
    if ring.is_empty() {
        return choose_random_by_filter(nodes, filter);
    }
    let key_hash = match key {
        Some(k) if !k.is_empty() => fnv1a_hash(k),
        _ => return choose_random_by_filter(nodes, filter),
    };
    let pos = ring.partition_point(|&(h, _)| h < key_hash);
    for &(_, node_idx) in ring[pos..].iter().chain(ring[..pos].iter()) {
        if filter.contains(node_idx)
            && let Some(node) = nodes.get(node_idx)
        {
            return Some(node.clone());
        }
    }
    choose_random_by_filter(nodes, filter)
}
