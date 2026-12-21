use std::cell::Cell;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use galax_model::LbPolicy;

use crate::node::LbNode;
use crate::rng;

/// WRR 调度表目标长度上限；正权重节点数不超过该值时调度表长度严格不超过上限。
const MAX_WRR_SCHEDULE_LEN: usize = 4096;
const BASE_VIRTUAL_NODES: usize = 160;
const MAX_VIRTUAL_NODES_PER_INSTANCE: usize = 640;
const MIN_VIRTUAL_NODES_PER_INSTANCE: usize = 16;
const CURSOR_SHARDS: usize = 16;

#[repr(align(64))]
struct PaddedCursor(AtomicUsize);

impl PaddedCursor {
    const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
}

impl Default for PaddedCursor {
    fn default() -> Self {
        Self::new()
    }
}

/// 缓存行隔离的分片原子游标：不同工作线程固定命中不同 64 字节对齐分片，
/// 彻底消除多核高并发下 `RoundRobin` / `WeightedRoundRobin` 的跨核缓存行乒乓。
pub struct ShardedCursor {
    shards: [PaddedCursor; CURSOR_SHARDS],
}

impl Default for ShardedCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedCursor {
    /// 创建一个零初始化的分片游标（支持 `static` 常量上下文）。
    pub const fn new() -> Self {
        Self {
            shards: [const { PaddedCursor::new() }; CURSOR_SHARDS],
        }
    }

    /// 返回当前线程绑定分片的单调递增值，避免多核缓存行乒乓。
    #[inline]
    pub fn next(&self) -> usize {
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
pub(super) enum CompiledSelector {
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
pub(super) fn build_selector(nodes: &[Arc<LbNode>], policy: LbPolicy) -> CompiledSelector {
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

/// 生成平滑加权轮询（SWRR）预计算周期索引表；正权重节点数超过上限时长度由节点数决定，
/// 否则严格缩放到 [`MAX_WRR_SCHEDULE_LEN`] 以内。
fn build_wrr_schedule(nodes: &[Arc<LbNode>]) -> Vec<usize> {
    let weights: Vec<u64> = nodes.iter().map(|n| n.instance.weight as u64).collect();
    let raw_total: u64 = weights.iter().fold(0u64, |acc, &w| acc.saturating_add(w));
    if raw_total == 0 {
        return Vec::new();
    }

    let scaled = scale_wrr_weights(&weights, raw_total);
    let total: i64 = scaled.iter().fold(0i64, |acc, &w| acc.saturating_add(w));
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

/// 将原始权重缩放到 WRR 调度表目标长度内，正权重节点至少分配 1 个槽位。
///
/// # 设计原理（Why）
/// 直接按 `div_ceil(divisor)` 缩放会让每个小权重节点至少获得 1 个槽位，
/// 大量小权重节点叠加单个大权重节点时总长度仍会突破上限。改为先为每个正权重节点
/// 预留 1 个基础槽位，再将剩余槽位按权重用最大余数法分配：正权重节点数不超过上限时，
/// 调度表长度恰好等于上限且比例失真最小；节点数本身超过上限时无法为每个节点分配
/// 多个槽位，退化为每节点 1 个槽位，此时长度受节点数而非权重绝对值约束。
fn scale_wrr_weights(weights: &[u64], raw_total: u64) -> Vec<i64> {
    if raw_total <= MAX_WRR_SCHEDULE_LEN as u64 {
        return weights.iter().map(|&w| w as i64).collect();
    }
    let positive_count = weights.iter().filter(|&&w| w > 0).count();
    if positive_count == 0 {
        return vec![0; weights.len()];
    }
    if positive_count >= MAX_WRR_SCHEDULE_LEN {
        return weights.iter().map(|&w| i64::from(w > 0)).collect();
    }

    let remaining = (MAX_WRR_SCHEDULE_LEN - positive_count) as u64;
    let mut extras = vec![0u64; weights.len()];
    let mut remainders: Vec<(u64, usize)> = Vec::with_capacity(positive_count);
    let mut allocated = 0u64;
    for (idx, &w) in weights.iter().enumerate() {
        if w == 0 {
            continue;
        }
        let numerator = (w as u128) * (remaining as u128);
        let base = (numerator / raw_total as u128) as u64;
        let rem = (numerator % raw_total as u128) as u64;
        extras[idx] = base;
        allocated = allocated.saturating_add(base);
        remainders.push((rem, idx));
    }

    let leftover = remaining.saturating_sub(allocated) as usize;
    if leftover > 0 && !remainders.is_empty() {
        remainders.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, idx) in remainders.into_iter().take(leftover) {
            extras[idx] = extras[idx].saturating_add(1);
        }
    }

    weights
        .iter()
        .enumerate()
        .map(|(idx, &w)| {
            if w == 0 {
                0
            } else {
                1i64 + i64::try_from(extras[idx]).unwrap_or(i64::MAX)
            }
        })
        .collect()
}

#[inline]
pub(super) fn compare_weighted_load(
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

#[inline]
pub(super) fn fnv1a_hash(bytes: &[u8]) -> u64 {
    fnv1a_hash_parts(&[bytes])
}

/// 对多个连续字节段做单次 FNV-1a 累积哈希，避免拼接分段产生临时缓冲。
#[inline]
fn fnv1a_hash_parts(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in *part {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[inline]
pub(super) fn rand_usize(limit: usize) -> usize {
    rng::fast_random(limit as u64) as usize
}

/// SplitMix64 终混函数：弥补 FNV-1a 对连续整数尾字节输入雪崩性较弱的问题，消除一致性哈希虚拟节点聚集。
#[inline]
fn splitmix64_finalize(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn build_consistent_hash_ring(nodes: &[Arc<LbNode>]) -> Vec<(u64, usize)> {
    let active_count = nodes.iter().filter(|n| n.instance.weight > 0).count();
    if active_count == 0 {
        return Vec::new();
    }
    let total_weight: u64 = nodes
        .iter()
        .fold(0u64, |acc, n| acc.saturating_add(n.instance.weight as u64));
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
            let v_bytes = v.to_le_bytes();
            let hash = splitmix64_finalize(fnv1a_hash_parts(&[id, &v_bytes]));
            ring.push((hash, idx));
        }
    }
    ring.sort_unstable_by_key(|&(h, _)| h);
    ring
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::ServiceInstance;
    use std::collections::HashMap;

    fn make_node(id: String, weight: u32) -> Arc<LbNode> {
        Arc::new(LbNode::new(Arc::new(ServiceInstance {
            instance_id: id,
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight,
            sni_host: None,
        })))
    }

    #[test]
    fn test_wrr_schedule_bound_with_many_small_weights() {
        let mut nodes: Vec<Arc<LbNode>> = (0..1000)
            .map(|idx| make_node(format!("small-{idx}"), 1))
            .collect();
        nodes.push(make_node("big".to_string(), 1_000_000));

        let schedule = build_wrr_schedule(&nodes);
        assert_eq!(
            schedule.len(),
            MAX_WRR_SCHEDULE_LEN,
            "大量小权重节点不应使调度表突破长度上限"
        );
        let big_count = schedule.iter().filter(|&&idx| idx == 1000).count();
        assert!(
            big_count > 2500,
            "大权重节点应获得主要调度槽位，实际 {big_count}"
        );
    }

    #[test]
    fn test_wrr_schedule_handles_positive_nodes_over_limit() {
        let nodes: Vec<Arc<LbNode>> = (0..(MAX_WRR_SCHEDULE_LEN + 5))
            .map(|idx| make_node(format!("n-{idx}"), 1))
            .collect();
        let schedule = build_wrr_schedule(&nodes);
        assert_eq!(
            schedule.len(),
            nodes.len(),
            "正权重节点数超过上限时每个节点至少保留一个槽位"
        );
    }
}
