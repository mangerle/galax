use crate::load_balancer::{LoadBalancer, fast_random};
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

/// 4. 加权随机负载均衡器 (Weighted Random)
pub struct WeightedRandomBalancer {
    index: AtomicUsize,
}

impl WeightedRandomBalancer {
    pub fn new() -> Self {
        Self {
            index: AtomicUsize::new(0),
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
        // 永远命中第一个实例,流量 100% 倾斜)。64 位平台上 usize 即 u64,无回绕风险。
        let total_weight: u64 = instances.iter().map(|inst| inst.weight as u64).sum();
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len());
            return Some(instances[rand_idx].clone());
        }

        // 在 [0, total_weight) 区间均匀采样,线性扫描累加权重命中
        let target = fast_random(&self.index, total_weight as usize) as u64;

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
