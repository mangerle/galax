use std::cell::Cell;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use galax_model::LbPolicy;

use crate::node::LbNode;
use crate::rng;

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

pub(super) fn choose_weighted_random_linear(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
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

pub(super) fn choose_least_connections(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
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

pub(super) fn choose_p2c(nodes: &[Arc<LbNode>]) -> Option<Arc<LbNode>> {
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
pub(super) fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[inline]
pub(super) fn rand_usize(limit: usize) -> usize {
    rng::fast_random(limit as u64) as usize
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
