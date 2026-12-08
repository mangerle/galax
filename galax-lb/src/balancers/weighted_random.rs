use crate::balancers::SnapshotCache;
use crate::load_balancer::LoadBalancer;
use crate::rng::fast_random;
use galax_discovery::ServiceInstance;
use std::sync::Arc;

struct WeightedPrefixSums {
    prefix_sums: Vec<u64>,
    total_weight: u64,
}

impl WeightedPrefixSums {
    fn build(instances: &[Arc<ServiceInstance>]) -> Self {
        let mut prefix_sums = Vec::with_capacity(instances.len());
        let mut acc = 0u64;
        for inst in instances {
            acc = acc.saturating_add(inst.weight as u64);
            prefix_sums.push(acc);
        }
        Self {
            prefix_sums,
            total_weight: acc,
        }
    }
}

/// 4. 加权随机负载均衡器 (Weighted Random)
///
/// 借助 [`SnapshotCache`] 预计算权重前缀和，将热路径从 `2 × O(N)` 线性扫描优化为 `O(log N)` 二分查找。
pub struct WeightedRandomBalancer {
    cache: SnapshotCache<WeightedPrefixSums>,
}

impl WeightedRandomBalancer {
    pub fn new() -> Self {
        Self {
            cache: SnapshotCache::new(),
        }
    }
}

impl Default for WeightedRandomBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for WeightedRandomBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        self.choose_versioned(instances, None, None)
    }

    fn choose_versioned(
        &self,
        instances: &[Arc<ServiceInstance>],
        _key: Option<&[u8]>,
        snapshot_version: Option<u64>,
    ) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }

        let entry = self
            .cache
            .get_or_build(instances, snapshot_version, WeightedPrefixSums::build);
        if entry.total_weight == 0 {
            let rand_idx = fast_random(instances.len() as u64) as usize;
            return Some(instances[rand_idx].clone());
        }

        let target = fast_random(entry.total_weight);
        let idx = entry.prefix_sums.partition_point(|&sum| sum <= target);
        instances.get(idx).or_else(|| instances.last()).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::ServiceInstance;

    fn instance(id: &str, weight: u32) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight,
            active_conns: Default::default(),
        })
    }

    #[test]
    fn test_huge_weights_do_not_starve_tail_instances() {
        // 回归:总权重 3×30 亿 = 90 亿 > 2^32。旧实现 PRNG 取值域 [0, 2^32),
        // target 永远 < 2^32,落在第二个实例累积区间之后的所有实例(此处是
        // 第三个)永远不会被选中,流量分布退化为 70%/30%/0%。
        let lb = WeightedRandomBalancer::new();
        let instances = vec![
            instance("a", 3_000_000_000),
            instance("b", 3_000_000_000),
            instance("c", 3_000_000_000),
        ];

        let mut selected = std::collections::HashSet::new();
        for _ in 0..200_000 {
            let chosen = lb.choose(&instances).expect("实例非空必能选出");
            selected.insert(chosen.instance_id.clone());
        }
        assert_eq!(
            selected.len(),
            3,
            "尾部实例被饿死:仅选出 {selected:?}(预期 a/b/c 全部出现)"
        );
    }
}
