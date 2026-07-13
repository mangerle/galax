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

        let total_weight: u32 = instances.iter().map(|inst| inst.weight).sum();
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len());
            return Some(instances[rand_idx].clone());
        }

        let rand_val = fast_random(&self.index, usize::MAX);
        let normalized = (rand_val as f64) / (usize::MAX as f64);
        let target = normalized * (total_weight as f64);

        let mut current_sum = 0.0;
        for inst in instances {
            current_sum += inst.weight as f64;
            if target < current_sum {
                return Some(inst.clone());
            }
        }

        instances.last().cloned()
    }
}
