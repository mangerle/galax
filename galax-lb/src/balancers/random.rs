use crate::load_balancer::{LoadBalancer, fast_random};
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// 2. 随机负载均衡器 (Random)
pub struct RandomBalancer {
    index: AtomicU64,
}

impl RandomBalancer {
    pub fn new() -> Self {
        Self {
            index: crate::load_balancer::new_random_state(),
        }
    }
}

impl Default for RandomBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for RandomBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        let rand_idx = fast_random(&self.index, instances.len() as u64) as usize;
        Some(instances[rand_idx].clone())
    }
}
