use crate::load_balancer::{LoadBalancer, fast_random};
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// 4. 加权随机负载均衡器 (Weighted Random)
pub struct WeightedRandomBalancer {
    index: AtomicU64,
}

impl WeightedRandomBalancer {
    pub fn new() -> Self {
        Self {
            index: crate::load_balancer::new_random_state(),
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
        if instances.is_empty() {
            return None;
        }

        // u64 求和/累加:u32 权重累加会溢出回绕(3 个 30 亿权重 => 回绕后 target
        // 永远命中第一个实例,流量 100% 倾斜)。采样同样依赖 64 位 fast_random:
        // 32 位 PRNG 取值域只有 [0, 2^32),总权重超过 2^32 时尾部实例会被饿死。
        let total_weight: u64 = instances.iter().map(|inst| inst.weight as u64).sum();
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len() as u64) as usize;
            return Some(instances[rand_idx].clone());
        }

        // 在 [0, total_weight) 区间均匀采样,线性扫描累加权重命中。
        // 保持 u64 与累加和比较:32 位平台上转 usize 会截断,总权重超 2^32 时
        // 尾部实例被饿死(见上方注释)。
        let target = fast_random(&self.index, total_weight);

        let mut current_sum = 0u64;
        for inst in instances {
            current_sum += inst.weight as u64;
            if target < current_sum {
                return Some(inst.clone());
            }
        }

        instances.last().cloned()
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
