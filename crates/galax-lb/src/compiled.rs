use std::sync::Arc;

use galax_model::LbPolicy;

use crate::node::LbNode;

mod filter;
pub(crate) mod selector;

use filter::{
    IndexFilter, choose_consistent_hash_by_filter, choose_least_connections_by_filter,
    choose_p2c_by_filter, choose_random_by_filter, choose_weighted_random_by_filter,
    choose_weighted_random_precomputed,
};
use selector::{CompiledSelector, build_selector};

#[cfg(test)]
#[path = "compiled_tests.rs"]
mod tests;

/// 单个服务的不可变编译期后端快照。
///
/// 热路径只需一次 `ArcSwap::load()` 即可同时获得健康节点切片、预编译选择器与连接追踪标志，
/// 彻底取代多级指针跳转与 `SnapshotCache` 指纹缓存（消除 FNV-1a 碰撞越界风险）。
pub struct CompiledBackendSet {
    pub nodes: Box<[Arc<LbNode>]>,
    selector: CompiledSelector,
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
        let filter = IndexFilter::All(self.nodes.len());
        self.choose_by_filter(&filter, key)
    }

    /// 基于下标切片在当前后端快照中零分配选点。
    ///
    /// 直接在预编译好的 `schedule` / `ring` 或 `indices` 切片上原地过滤选点，
    /// 彻底消除 `Vec<Arc<LbNode>>` 临时分配与 WRR 调度表/一致性哈希环的每请求重建。
    pub fn choose_by_indices(&self, indices: &[usize], key: Option<&[u8]>) -> Option<Arc<LbNode>> {
        let strictly_sorted = indices.windows(2).all(|window| window[0] < window[1]);
        let filter = if strictly_sorted
            && self.nodes.len() <= 128
            && indices.iter().all(|&idx| idx < self.nodes.len())
        {
            let mut mask = 0u128;
            for &idx in indices {
                mask |= 1u128 << idx;
            }
            IndexFilter::Bitmask128(mask)
        } else if strictly_sorted {
            IndexFilter::SliceSorted(indices)
        } else {
            IndexFilter::Slice(indices)
        };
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

    /// 全量候选与过滤后候选共享的统一选点实现。
    ///
    /// 所有策略只在 [`IndexFilter`] 抽象上执行一次，候选集合通过无分配视图传入，
    /// 避免全量路径、位图路径与下标路径各自维护一套策略分支而产生行为漂移。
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
            CompiledSelector::Random => choose_random_by_filter(&self.nodes, filter),
            CompiledSelector::WeightedRoundRobin { schedule, cursor } => {
                if matches!(filter, IndexFilter::All(_)) && !schedule.is_empty() {
                    let node_idx = schedule[cursor.next() % schedule.len()];
                    return self.nodes.get(node_idx).cloned();
                }
                // 过滤子集路径直接按剩余候选真实权重轮询，消除最多 4096 槽位线性扫描
                // 以及“跳过区间被后续首个合法节点吸收”引发的权重失真。
                let mut total_weight = 0u64;
                filter.for_each(|idx| {
                    if let Some(node) = self.nodes.get(idx) {
                        total_weight = total_weight.saturating_add(u64::from(node.instance.weight));
                    }
                });
                if total_weight > 0 {
                    let mut target = (cursor.next() as u64) % total_weight;
                    let mut chosen = None;
                    filter.for_each(|idx| {
                        if chosen.is_some() {
                            return;
                        }
                        if let Some(node) = self.nodes.get(idx) {
                            let w = u64::from(node.instance.weight);
                            if w > 0 {
                                if target < w {
                                    chosen = Some(idx);
                                } else {
                                    target -= w;
                                }
                            }
                        }
                    });
                    if let Some(idx) = chosen {
                        return self.nodes.get(idx).cloned();
                    }
                }
                let pick = cursor.next() % candidate_count;
                filter
                    .nth(pick)
                    .and_then(|idx| self.nodes.get(idx))
                    .cloned()
            }
            CompiledSelector::WeightedRandom {
                prefix_sums,
                total_weight,
            } => {
                if matches!(filter, IndexFilter::All(_)) {
                    choose_weighted_random_precomputed(
                        &self.nodes,
                        prefix_sums,
                        *total_weight,
                        filter,
                    )
                } else {
                    choose_weighted_random_by_filter(&self.nodes, filter)
                }
            }
            CompiledSelector::LeastConnections => {
                choose_least_connections_by_filter(&self.nodes, filter)
            }
            CompiledSelector::PowerOfTwoChoices => choose_p2c_by_filter(&self.nodes, filter),
            CompiledSelector::ConsistentHash { ring } => {
                choose_consistent_hash_by_filter(&self.nodes, ring, filter, key)
            }
        }
    }
}
