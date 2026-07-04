use crate::load_balancer::{LbContext, LoadBalancer};
use galax_discovery::ServiceInstance;
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 2. 随机负载均衡器 (Random)
pub struct RandomBalancer {
    pub index: AtomicUsize,
}

impl LoadBalancer for RandomBalancer {
    fn choose(
        &self,
        instances: &[ServiceInstance],
        _ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
        if instances.is_empty() {
            return None;
        }
        let idx = self.index.fetch_add(1, Ordering::Relaxed);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&idx, &mut hasher);
        let rand_idx = (hasher.finish() as usize) % instances.len();
        Some(instances[rand_idx].clone())
    }
}
