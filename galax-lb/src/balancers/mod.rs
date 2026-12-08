pub mod consistent_hash;
pub mod least_connections;
pub mod p2c;
pub mod random;
pub mod round_robin;
pub mod weighted_random;
pub mod weighted_round_robin;

pub use consistent_hash::ConsistentHashBalancer;
pub use least_connections::LeastConnectionsBalancer;
pub use p2c::PowerOfTwoChoicesBalancer;
pub use random::RandomBalancer;
pub use round_robin::RoundRobinBalancer;
pub use weighted_random::WeightedRandomBalancer;
pub use weighted_round_robin::WeightedRoundRobinBalancer;

use arc_swap::ArcSwap;
use galax_discovery::ServiceInstance;
use mini_moka::sync::Cache;
use std::cmp::Ordering;
use std::sync::Arc;

const SUBSET_CACHE_CAPACITY: u64 = 64;

struct PrimarySnapshot<V> {
    /// 主快照单调版本号（仅主干全量健康实例传入 `Some(version)`，彻底消除每请求指纹计算与 ABA 风险）
    version: Option<u64>,
    fingerprint: u64,
    value: Arc<V>,
}

/// 基于版本号（主路径）与 `(instance_id, weight)` 指纹（子集路径）的预计算快照缓存。
///
/// # 设计原理（Why）
/// - **主路径 O(1) 零指纹计算**：当 `ServiceLoadBalancer` 传入主快照单调 `version` 时，
///   热路径仅比对单个 `u64` 版本号即可无锁命中 `primary` 槽位，彻底跳过全切片指纹遍历。
/// - **多子集 LRU 隔离不覆写主槽**：灰度/泳道过滤产生子集切片（`version == None`）时，
///   走有界 `mini_moka::sync::Cache`（上限 64，LRU 淘汰不雪崩），且绝不覆写 `primary` 槽位。
pub(crate) struct SnapshotCache<V: Send + Sync + 'static> {
    primary: ArcSwap<Option<PrimarySnapshot<V>>>,
    subsets: Cache<u64, Arc<V>>,
}

impl<V: Send + Sync + 'static> SnapshotCache<V> {
    pub(crate) fn new() -> Self {
        Self {
            primary: ArcSwap::from_pointee(None),
            subsets: Cache::new(SUBSET_CACHE_CAPACITY),
        }
    }

    pub(crate) fn get_or_build<F>(
        &self,
        instances: &[Arc<ServiceInstance>],
        version: Option<u64>,
        build: F,
    ) -> Arc<V>
    where
        F: FnOnce(&[Arc<ServiceInstance>]) -> V,
    {
        if let Some(ver) = version {
            let guard = self.primary.load();
            if let Some(ref primary) = **guard
                && primary.version == Some(ver)
            {
                return primary.value.clone();
            }
            drop(guard);

            let fp = instances_fingerprint(instances);
            let built = Arc::new(build(instances));
            self.primary.store(Arc::new(Some(PrimarySnapshot {
                version: Some(ver),
                fingerprint: fp,
                value: built.clone(),
            })));
            return built;
        }

        // 无版本号路径（灰度/泳道过滤子集，或独立单测调用）
        let fp = instances_fingerprint(instances);
        let guard = self.primary.load();
        if let Some(ref primary) = **guard
            && primary.fingerprint == fp
        {
            return primary.value.clone();
        }
        let primary_empty = guard.is_none();
        drop(guard);

        if let Some(existing) = self.subsets.get(&fp) {
            return existing;
        }

        let built = Arc::new(build(instances));
        if primary_empty {
            self.primary.store(Arc::new(Some(PrimarySnapshot {
                version: None,
                fingerprint: fp,
                value: built.clone(),
            })));
        } else {
            self.subsets.insert(fp, built.clone());
        }
        built
    }
}

#[inline]
fn instances_fingerprint(instances: &[Arc<ServiceInstance>]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ (instances.len() as u64);
    for inst in instances {
        for &b in inst.instance_id.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= inst.weight as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// 比较两个实例的归一化加权负载（`active_conns / weight`），返回 `Ordering::Less` 表示实例 A 负载更低（更优）。
///
/// # 设计原理（Why）
/// - 使用 `u128` 交叉乘法 `conns_a * weight_b` vs `conns_b * weight_a` 替代浮点除法，
///   既避免整数溢出与浮点精度损失，又消除除法指令开销。
/// - 权重为 0 的实例视为无穷大负载，仅当全部实例权重均为 0 时才相互比较连接数。
/// - 当归一化负载相等（含双零连接）时，优先挑选权重更高的实例，保证异构机器冷启动阶段的容量倾斜。
#[inline]
pub(crate) fn compare_weighted_load(
    conns_a: usize,
    weight_a: u32,
    conns_b: usize,
    weight_b: u32,
) -> Ordering {
    match (weight_a > 0, weight_b > 0) {
        (true, true) => {
            let lhs = (conns_a as u128) * (weight_b as u128);
            let rhs = (conns_b as u128) * (weight_a as u128);
            lhs.cmp(&rhs).then_with(|| weight_b.cmp(&weight_a))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => conns_a.cmp(&conns_b),
    }
}
