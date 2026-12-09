use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;

use crate::node::LbNode;
use crate::rng;

use super::selector::{compare_weighted_load, fnv1a_hash, rand_usize};

/// 零堆分配的下标集合过滤器（128 节点以内使用栈上 `u128` 位掩码）。
pub(super) enum IndexFilter<'a> {
    Bitmask128(u128),
    Slice(&'a [usize]),
    NodeSubset {
        nodes: &'a [Arc<LbNode>],
        subset: &'a [Arc<LbNode>],
    },
}

impl<'a> IndexFilter<'a> {
    #[inline]
    pub(super) fn from_nodes(
        nodes: &'a [Arc<LbNode>],
        subset: &'a [Arc<LbNode>],
    ) -> IndexFilter<'a> {
        IndexFilter::NodeSubset { nodes, subset }
    }

    #[inline]
    pub(super) fn contains(&self, idx: usize) -> bool {
        match self {
            Self::Bitmask128(mask) => idx < 128 && (*mask & (1u128 << idx)) != 0,
            Self::Slice(slice) => slice.contains(&idx),
            Self::NodeSubset { nodes, subset } => nodes
                .get(idx)
                .is_some_and(|node| subset.iter().any(|candidate| Arc::ptr_eq(node, candidate))),
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Bitmask128(mask) => mask.count_ones() as usize,
            Self::Slice(indices) => indices.len(),
            Self::NodeSubset { nodes, .. } => {
                (0..nodes.len()).filter(|&idx| self.contains(idx)).count()
            }
        }
    }

    #[inline]
    pub(super) fn nth(&self, mut rank: usize) -> Option<usize> {
        match self {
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
            Self::Slice(indices) => indices.get(rank).copied(),
            Self::NodeSubset { nodes, .. } => {
                (0..nodes.len()).filter(|&idx| self.contains(idx)).nth(rank)
            }
        }
    }

    #[inline]
    pub(super) fn for_each(&self, mut f: impl FnMut(usize)) {
        match self {
            Self::Bitmask128(mask) => {
                let mut remaining = *mask;
                while remaining != 0 {
                    let idx = remaining.trailing_zeros() as usize;
                    f(idx);
                    remaining &= remaining - 1;
                }
            }
            Self::Slice(indices) => {
                for &idx in *indices {
                    f(idx);
                }
            }
            Self::NodeSubset { nodes, .. } => {
                for idx in 0..nodes.len() {
                    if self.contains(idx) {
                        f(idx);
                    }
                }
            }
        }
    }
}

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

pub(super) fn choose_least_connections_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let first = filter.nth(0).and_then(|idx| nodes.get(idx))?;
    let mut best_node = first;
    let mut best_conns = first.active_conns();
    let mut best_weight = first.instance.weight;
    let mut zero_tie_count = usize::from(best_conns == 0 && best_weight > 0);

    filter.for_each(|idx| {
        let Some(node) = nodes.get(idx) else {
            return;
        };
        let conns = node.active_conns();
        let weight = node.instance.weight;
        let ord = compare_weighted_load(conns, weight, best_conns, best_weight);
        if ord == CmpOrdering::Less {
            best_node = node;
            best_conns = conns;
            best_weight = weight;
            zero_tie_count = usize::from(conns == 0 && weight > 0);
        } else if ord == CmpOrdering::Equal && conns == 0 && weight > 0 && best_conns == 0 {
            zero_tie_count += 1;
            if rand_usize(zero_tie_count) == 0 {
                best_node = node;
                best_weight = weight;
            }
        }
    });
    Some(best_node.clone())
}

pub(super) fn choose_p2c_by_filter(
    nodes: &[Arc<LbNode>],
    filter: &IndexFilter<'_>,
) -> Option<Arc<LbNode>> {
    let len = filter.len();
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

pub(super) fn choose_consistent_hash(
    nodes: &[Arc<LbNode>],
    ring: &[(u64, usize)],
    key: Option<&[u8]>,
) -> Option<Arc<LbNode>> {
    if ring.is_empty() {
        let idx = rand_usize(nodes.len());
        return Some(nodes[idx].clone());
    }
    let key_hash = match key {
        Some(k) if !k.is_empty() => fnv1a_hash(k),
        _ => {
            let idx = rand_usize(nodes.len());
            return Some(nodes[idx].clone());
        }
    };
    let pos = ring.partition_point(|&(h, _)| h < key_hash);
    let (_, node_idx) = ring.get(pos).copied().unwrap_or(ring[0]);
    nodes.get(node_idx).cloned()
}
