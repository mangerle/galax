use std::cell::Cell;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use galax_common::LbPolicy;

use crate::node::LbNode;
use crate::rng;

#[cfg(test)]
#[path = "compiled_tests.rs"]
mod tests;

const MAX_WRR_SCHEDULE_LEN: usize = 4096;
const BASE_VIRTUAL_NODES: usize = 160;
const MAX_VIRTUAL_NODES_PER_INSTANCE: usize = 640;
const MIN_VIRTUAL_NODES_PER_INSTANCE: usize = 16;
const CURSOR_SHARDS: usize = 16;

#[repr(align(64))]
struct PaddedCursor(AtomicUsize);

impl Default for PaddedCursor {
    fn default() -> Self {
        Self(AtomicUsize::new(0))
    }
}

/// 缓存行隔离的分片原子游标：不同工作线程固定命中不同 64 字节对齐分片，
/// 彻底消除多核高并发下 `RoundRobin` / `WeightedRoundRobin` 的跨核缓存行乒乓。
pub struct ShardedCursor {
    shards: [PaddedCursor; CURSOR_SHARDS],
}

impl ShardedCursor {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| PaddedCursor::default()),
        }
    }

    #[inline]
    fn next(&self) -> usize {
        static NEXT_THREAD_SLOT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static THREAD_SLOT: Cell<Option<usize>> = const { Cell::new(None) };
        }
        let slot = THREAD_SLOT.with(|cell| match cell.get() {
            Some(s) => s,
            None => {
                let s = NEXT_THREAD_SLOT.fetch_add(1, Ordering::Relaxed) % CURSOR_SHARDS;
                cell.set(Some(s));
                s
            }
        });
        self.shards[slot].0.fetch_add(1, Ordering::Relaxed)
    }
}

/// 预编译负载均衡选择器（针对已构建节点列表的零分配热路径调度结构）。
pub enum CompiledSelector {
    RoundRobin {
        cursor: ShardedCursor,
    },
    Random,
    WeightedRoundRobin {
        schedule: Box<[usize]>,
        cursor: ShardedCursor,
    },
    WeightedRandom {
        prefix_sums: Box<[u64]>,
        total_weight: u64,
    },
    LeastConnections,
    PowerOfTwoChoices,
    ConsistentHash {
        /// `(hash, node_idx)` 按 hash 升序排列的虚拟节点环
        ring: Box<[(u64, usize)]>,
    },
}

/// 单个服务的不可变编译期后端快照。
///
/// 热路径只需一次 `ArcSwap::load()` 即可同时获得健康节点切片、预编译选择器与连接追踪标志，
/// 彻底取代多级指针跳转与 `SnapshotCache` 指纹缓存（消除 FNV-1a 碰撞越界风险）。
pub struct CompiledBackendSet {
    pub nodes: Box<[Arc<LbNode>]>,
    pub selector: CompiledSelector,
    pub policy: LbPolicy,
    pub track_conns: bool,
}

impl CompiledBackendSet {
    /// 将健康节点列表与负载均衡策略编译为不可变调度快照。
    pub fn compile(nodes: Vec<Arc<LbNode>>, policy: LbPolicy) -> Self {
        let selector = build_selector(&nodes, policy);
        let track_conns = matches!(
            policy,
            LbPolicy::LeastConnections | LbPolicy::PowerOfTwoChoices
        );
        Self {
            nodes: nodes.into_boxed_slice(),
            selector,
            policy,
            track_conns,
        }
    }

    /// 主路径 O(1) / O(log N) 选择一个节点（零堆分配、零二次查表）。
    pub fn choose(&self, key: Option<&[u8]>) -> Option<Arc<LbNode>> {
        if self.nodes.is_empty() {
            return None;
        }
        if self.nodes.len() == 1 {
            return Some(self.nodes[0].clone());
        }
        match &self.selector {
            CompiledSelector::RoundRobin { cursor } => {
                let idx = cursor.next() % self.nodes.len();
                Some(self.nodes[idx].clone())
            }
            CompiledSelector::Random => {
                let idx = rand_usize(self.nodes.len());
                Some(self.nodes[idx].clone())
            }
            CompiledSelector::WeightedRoundRobin { schedule, cursor } => {
                if schedule.is_empty() {
                    let idx = rand_usize(self.nodes.len());
                    return Some(self.nodes[idx].clone());
                }
                let step = cursor.next() % schedule.len();
                Some(self.nodes[schedule[step]].clone())
            }
            CompiledSelector::WeightedRandom {
                prefix_sums,
                total_weight,
            } => {
                if *total_weight == 0 || prefix_sums.is_empty() {
                    let idx = rand_usize(self.nodes.len());
                    return Some(self.nodes[idx].clone());
                }
                let target = rng::fast_random(*total_weight);
                let idx = prefix_sums.partition_point(|&sum| sum <= target);
                self.nodes.get(idx).cloned()
            }
            CompiledSelector::LeastConnections => choose_least_connections(&self.nodes),
            CompiledSelector::PowerOfTwoChoices => choose_p2c(&self.nodes),
            CompiledSelector::ConsistentHash { ring } => {
                choose_consistent_hash(&self.nodes, ring, key)
            }
        }
    }

    /// 基于下标切片在当前后端快照中零分配选点。
    ///
    /// 直接在预编译好的 `schedule` / `ring` 或 `indices` 切片上原地过滤选点，
    /// 彻底消除 `Vec<Arc<LbNode>>` 临时分配与 WRR 调度表/一致性哈希环的每请求重建。
    pub fn choose_by_indices(&self, indices: &[usize], key: Option<&[u8]>) -> Option<Arc<LbNode>> {
        let filter = IndexFilter::Slice(indices);
        self.choose_by_filter(&filter, key)
    }

    /// 基于 128 位候选位图在当前后端快照中零分配选点。
    ///
    /// 插件过滤后的常见小规模候选集直接以位图传递，无需再次构造下标 `Vec`；超过
    /// 128 个后端时调用方应使用 [`Self::choose_by_indices`]。
    pub fn choose_by_bitmask(&self, mask: u128, key: Option<&[u8]>) -> Option<Arc<LbNode>> {
        let mask = if self.nodes.len() >= 128 {
            mask
        } else {
            mask & ((1u128 << self.nodes.len()) - 1)
        };
        self.choose_by_filter(&IndexFilter::Bitmask128(mask), key)
    }

    fn choose_by_filter(
        &self,
        filter: &IndexFilter<'_>,
        key: Option<&[u8]>,
    ) -> Option<Arc<LbNode>> {
        let candidate_count = filter.len();
        if candidate_count == 0 || self.nodes.is_empty() {
            return None;
        }
        if candidate_count == 1 {
            return filter.nth(0).and_then(|idx| self.nodes.get(idx)).cloned();
        }
        match &self.selector {
            CompiledSelector::RoundRobin { cursor } => {
                let pick = cursor.next() % candidate_count;
                filter
                    .nth(pick)
                    .and_then(|idx| self.nodes.get(idx))
                    .cloned()
            }
            CompiledSelector::Random => {
                let pick = rand_usize(candidate_count);
                filter
                    .nth(pick)
                    .and_then(|idx| self.nodes.get(idx))
                    .cloned()
            }
            CompiledSelector::WeightedRoundRobin { schedule, cursor } => {
                if !schedule.is_empty() {
                    let start = cursor.next() % schedule.len();
                    for &node_idx in schedule[start..].iter().chain(schedule[..start].iter()) {
                        if filter.contains(node_idx) {
                            return self.nodes.get(node_idx).cloned();
                        }
                    }
                }
                let pick = cursor.next() % candidate_count;
                filter
                    .nth(pick)
                    .and_then(|idx| self.nodes.get(idx))
                    .cloned()
            }
            CompiledSelector::WeightedRandom { .. } => {
                choose_weighted_random_by_filter(&self.nodes, filter)
            }
            CompiledSelector::LeastConnections => {
                choose_least_connections_by_filter(&self.nodes, filter)
            }
            CompiledSelector::PowerOfTwoChoices => choose_p2c_by_filter(&self.nodes, filter),
            CompiledSelector::ConsistentHash { ring } => {
                if ring.is_empty() {
                    let pick = rand_usize(candidate_count);
                    return filter
                        .nth(pick)
                        .and_then(|idx| self.nodes.get(idx))
                        .cloned();
                }
                let key_hash = match key {
                    Some(k) if !k.is_empty() => fnv1a_hash(k),
                    _ => {
                        let pick = rand_usize(candidate_count);
                        return filter
                            .nth(pick)
                            .and_then(|idx| self.nodes.get(idx))
                            .cloned();
                    }
                };
                let pos = ring.partition_point(|&(h, _)| h < key_hash);
                for &(_, node_idx) in ring[pos..].iter().chain(ring[..pos].iter()) {
                    if filter.contains(node_idx) {
                        return self.nodes.get(node_idx).cloned();
                    }
                }
                let pick = rand_usize(candidate_count);
                filter
                    .nth(pick)
                    .and_then(|idx| self.nodes.get(idx))
                    .cloned()
            }
        }
    }

    /// 为插件/重试过滤后的子集按当前策略选择一个节点（零缓存、零指纹碰撞）。
    pub fn choose_subset(&self, subset: &[Arc<LbNode>], key: Option<&[u8]>) -> Option<Arc<LbNode>> {
        if subset.is_empty() {
            return None;
        }
        if subset.len() == 1 {
            return Some(subset[0].clone());
        }
        match &self.selector {
            CompiledSelector::RoundRobin { cursor } => {
                let idx = cursor.next() % subset.len();
                Some(subset[idx].clone())
            }
            CompiledSelector::WeightedRoundRobin { schedule, cursor } => {
                let filter = IndexFilter::from_nodes(&self.nodes, subset);
                if !schedule.is_empty() {
                    let start = cursor.next() % schedule.len();
                    for &node_idx in schedule[start..].iter().chain(schedule[..start].iter()) {
                        if filter.contains(node_idx) {
                            return self.nodes.get(node_idx).cloned();
                        }
                    }
                }
                let idx = cursor.next() % subset.len();
                Some(subset[idx].clone())
            }
            CompiledSelector::Random => {
                let idx = rand_usize(subset.len());
                Some(subset[idx].clone())
            }
            CompiledSelector::WeightedRandom { .. } => choose_weighted_random_linear(subset),
            CompiledSelector::LeastConnections => choose_least_connections(subset),
            CompiledSelector::PowerOfTwoChoices => choose_p2c(subset),
            CompiledSelector::ConsistentHash { ring } => {
                if ring.is_empty() {
                    let idx = rand_usize(subset.len());
                    return Some(subset[idx].clone());
                }
                let key_hash = match key {
                    Some(k) if !k.is_empty() => fnv1a_hash(k),
                    _ => {
                        let idx = rand_usize(subset.len());
                        return Some(subset[idx].clone());
                    }
                };
                let filter = IndexFilter::from_nodes(&self.nodes, subset);
                let pos = ring.partition_point(|&(h, _)| h < key_hash);
                for &(_, node_idx) in ring[pos..].iter().chain(ring[..pos].iter()) {
                    if filter.contains(node_idx) {
                        return self.nodes.get(node_idx).cloned();
                    }
                }
                let idx = rand_usize(subset.len());
                Some(subset[idx].clone())
            }
        }
    }
}

fn build_selector(nodes: &[Arc<LbNode>], policy: LbPolicy) -> CompiledSelector {
    match policy {
        LbPolicy::RoundRobin => CompiledSelector::RoundRobin {
            cursor: ShardedCursor::new(),
        },
        LbPolicy::Random => CompiledSelector::Random,
        LbPolicy::WeightedRoundRobin => CompiledSelector::WeightedRoundRobin {
            schedule: build_wrr_schedule(nodes).into_boxed_slice(),
            cursor: ShardedCursor::new(),
        },
        LbPolicy::WeightedRandom => {
            let (prefix_sums, total_weight) = build_prefix_sums(nodes);
            CompiledSelector::WeightedRandom {
                prefix_sums: prefix_sums.into_boxed_slice(),
                total_weight,
            }
        }
        LbPolicy::LeastConnections => CompiledSelector::LeastConnections,
        LbPolicy::PowerOfTwoChoices => CompiledSelector::PowerOfTwoChoices,
        LbPolicy::ConsistentHash => CompiledSelector::ConsistentHash {
            ring: build_consistent_hash_ring(nodes).into_boxed_slice(),
        },
    }
}

fn build_prefix_sums(nodes: &[Arc<LbNode>]) -> (Vec<u64>, u64) {
    let mut prefix = Vec::with_capacity(nodes.len());
    let mut sum: u64 = 0;
    for node in nodes {
        sum = sum.saturating_add(node.instance.weight as u64);
        prefix.push(sum);
    }
    (prefix, sum)
}

fn choose_weighted_random_linear(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
    let total: u64 = nodes
        .iter()
        .fold(0u64, |acc, n| acc.saturating_add(n.instance.weight as u64));
    if total == 0 {
        let idx = rand_usize(nodes.len());
        return Some(nodes[idx].clone());
    }
    let target = rng::fast_random(total);
    let mut acc: u64 = 0;
    for node in nodes {
        acc = acc.saturating_add(node.instance.weight as u64);
        if acc > target {
            return Some(node.clone());
        }
    }
    nodes.last().cloned()
}

/// 生成平滑加权轮询（SWRR）预计算周期索引表，必要时等比例缩放避免调度表爆炸。
fn build_wrr_schedule(nodes: &[Arc<LbNode>]) -> Vec<usize> {
    let weights: Vec<u64> = nodes.iter().map(|n| n.instance.weight as u64).collect();
    let raw_total: u64 = weights.iter().sum();
    if raw_total == 0 {
        return Vec::new();
    }

    let scaled: Vec<i64> = if raw_total > MAX_WRR_SCHEDULE_LEN as u64 {
        let divisor = raw_total.div_ceil(MAX_WRR_SCHEDULE_LEN as u64);
        weights
            .iter()
            .map(|&w| {
                if w == 0 {
                    0
                } else {
                    w.div_ceil(divisor) as i64
                }
            })
            .collect()
    } else {
        weights.iter().map(|&w| w as i64).collect()
    };

    let total: i64 = scaled.iter().sum();
    if total <= 0 {
        return Vec::new();
    }

    let mut current = vec![0i64; nodes.len()];
    let mut schedule = Vec::with_capacity(total as usize);
    for _ in 0..total {
        let mut best_idx = 0usize;
        let mut best_val = i64::MIN;
        for (i, (&eff, cur)) in scaled.iter().zip(current.iter_mut()).enumerate() {
            *cur += eff;
            if *cur > best_val {
                best_val = *cur;
                best_idx = i;
            }
        }
        current[best_idx] -= total;
        schedule.push(best_idx);
    }
    schedule
}

#[inline]
fn compare_weighted_load(
    active_a: usize,
    weight_a: u32,
    active_b: usize,
    weight_b: u32,
) -> CmpOrdering {
    match (weight_a, weight_b) {
        (0, 0) => active_a.cmp(&active_b),
        (0, _) => CmpOrdering::Greater,
        (_, 0) => CmpOrdering::Less,
        (wa, wb) => {
            let lhs = (active_a as u128) * (wb as u128);
            let rhs = (active_b as u128) * (wa as u128);
            lhs.cmp(&rhs)
        }
    }
}

fn choose_least_connections(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
    let first = nodes.first()?;
    let mut best_idx = 0usize;
    let mut best_conns = first.active_conns();
    let mut best_weight = first.instance.weight;
    let mut zero_tie_count = usize::from(best_conns == 0 && best_weight > 0);
    let mut zero_tie_chosen = 0usize;

    for (idx, node) in nodes.iter().enumerate().skip(1) {
        let conns = node.active_conns();
        let weight = node.instance.weight;
        let ord = compare_weighted_load(conns, weight, best_conns, best_weight);
        if ord == CmpOrdering::Less {
            best_idx = idx;
            best_conns = conns;
            best_weight = weight;
            zero_tie_count = usize::from(conns == 0 && weight > 0);
            zero_tie_chosen = idx;
        } else if ord == CmpOrdering::Equal && conns == 0 && weight > 0 && best_conns == 0 {
            zero_tie_count += 1;
            if rand_usize(zero_tie_count) == 0 {
                zero_tie_chosen = idx;
                best_idx = idx;
                best_weight = weight;
            }
        }
    }
    let _ = zero_tie_chosen;
    Some(nodes[best_idx].clone())
}

fn choose_p2c(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
    let len = nodes.len();
    let idx_a = rand_usize(len);
    let mut idx_b = rand_usize(len - 1);
    if idx_b >= idx_a {
        idx_b += 1;
    }
    let a = &nodes[idx_a];
    let b = &nodes[idx_b];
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

#[inline]
fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn build_consistent_hash_ring(nodes: &[Arc<LbNode>]) -> Vec<(u64, usize)> {
    let active_count = nodes.iter().filter(|n| n.instance.weight > 0).count();
    if active_count == 0 {
        return Vec::new();
    }
    let total_weight: u64 = nodes.iter().map(|n| n.instance.weight as u64).sum();
    let avg_weight = (total_weight / active_count as u64).max(1);

    let mut ring = Vec::with_capacity(active_count * BASE_VIRTUAL_NODES);
    for (idx, node) in nodes.iter().enumerate() {
        if node.instance.weight == 0 {
            continue;
        }
        let w = node.instance.weight as u64;
        let vnodes = ((BASE_VIRTUAL_NODES as u64 * w) / avg_weight).clamp(
            MIN_VIRTUAL_NODES_PER_INSTANCE as u64,
            MAX_VIRTUAL_NODES_PER_INSTANCE as u64,
        ) as usize;
        let id = node.instance.instance_id.as_bytes();
        for v in 0..vnodes {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for &b in id {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            for &b in &v.to_le_bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            ring.push((hash, idx));
        }
    }
    ring.sort_unstable_by_key(|&(h, _)| h);
    ring
}

/// 零堆分配的下标集合过滤器（128 节点以内使用栈上 `u128` 位掩码）。
enum IndexFilter<'a> {
    Bitmask128(u128),
    Slice(&'a [usize]),
    NodeSubset {
        nodes: &'a [Arc<LbNode>],
        subset: &'a [Arc<LbNode>],
    },
}

impl<'a> IndexFilter<'a> {
    #[inline]
    fn from_nodes(nodes: &'a [Arc<LbNode>], subset: &'a [Arc<LbNode>]) -> IndexFilter<'a> {
        IndexFilter::NodeSubset { nodes, subset }
    }

    #[inline]
    fn contains(&self, idx: usize) -> bool {
        match self {
            Self::Bitmask128(mask) => idx < 128 && (*mask & (1u128 << idx)) != 0,
            Self::Slice(slice) => slice.contains(&idx),
            Self::NodeSubset { nodes, subset } => nodes
                .get(idx)
                .is_some_and(|node| subset.iter().any(|candidate| Arc::ptr_eq(node, candidate))),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Bitmask128(mask) => mask.count_ones() as usize,
            Self::Slice(indices) => indices.len(),
            Self::NodeSubset { nodes, .. } => {
                (0..nodes.len()).filter(|&idx| self.contains(idx)).count()
            }
        }
    }

    #[inline]
    fn nth(&self, mut rank: usize) -> Option<usize> {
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
    fn for_each(&self, mut f: impl FnMut(usize)) {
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

fn choose_weighted_random_by_filter(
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

fn choose_least_connections_by_filter(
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

fn choose_p2c_by_filter(nodes: &[Arc<LbNode>], filter: &IndexFilter<'_>) -> Option<Arc<LbNode>> {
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

fn choose_consistent_hash(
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

#[inline]
fn rand_usize(limit: usize) -> usize {
    rng::fast_random(limit as u64) as usize
}
