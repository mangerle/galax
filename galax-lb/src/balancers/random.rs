use crate::load_balancer::{LoadBalancer, fast_random};
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;


/// 2. 随机负载均衡器 (Random)
pub struct RandomBalancer {
    pub index: AtomicUsize,
}

impl LoadBalancer for RandomBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        let rand_idx = fast_random(&self.index, instances.len());
        Some(instances[rand_idx].clone())
    }
}

