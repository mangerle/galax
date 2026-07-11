use crate::load_balancer::LoadBalancer;
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 1. 轮询负载均衡器 (Round-Robin)
pub struct RoundRobinBalancer {
    index: AtomicUsize,
}

impl RoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            index: AtomicUsize::new(0),
        }
    }
}

impl Default for RoundRobinBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for RoundRobinBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        let idx = self.index.fetch_add(1, Ordering::Relaxed);
        Some(instances[idx % instances.len()].clone())
    }
}
