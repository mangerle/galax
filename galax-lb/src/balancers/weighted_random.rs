use crate::load_balancer::{LbContext, LoadBalancer};
use galax_discovery::ServiceInstance;
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 4. 加权随机负载均衡器 (Weighted Random)
pub struct WeightedRandomBalancer {
    pub index: AtomicUsize,
}

impl LoadBalancer for WeightedRandomBalancer {
    fn choose(
        &self,
        instances: &[ServiceInstance],
        _ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
        if instances.is_empty() {
            return None;
        }

        let total_weight: u32 = instances.iter().map(|inst| inst.weight).sum();
        if total_weight == 0 {
            let idx = self.index.fetch_add(1, Ordering::Relaxed);
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&idx, &mut hasher);
            let rand_idx = (hasher.finish() as usize) % instances.len();
            return Some(instances[rand_idx].clone());
        }

        let idx = self.index.fetch_add(1, Ordering::Relaxed);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&idx, &mut hasher);
        let hash_val = hasher.finish();
        let normalized = (hash_val as f64) / (u64::MAX as f64);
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
