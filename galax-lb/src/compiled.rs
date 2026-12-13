use std::sync::Arc;

use galax_model::LbPolicy;

use crate::node::LbNode;
use crate::rng;

mod filter;
pub(crate) mod selector;

use filter::{
    IndexFilter, choose_consistent_hash, choose_least_connections_by_filter, choose_p2c_by_filter,
    choose_weighted_random_by_filter,
};
use selector::{
    CompiledSelector, build_selector, choose_least_connections, choose_p2c,
    choose_weighted_random_linear, fnv1a_hash, rand_usize,
};

#[cfg(test)]
#[path = "compiled_tests.rs"]
mod tests;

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
