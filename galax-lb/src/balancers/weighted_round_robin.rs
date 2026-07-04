use crate::load_balancer::{LbContext, LoadBalancer};
use galax_discovery::ServiceInstance;
use std::collections::HashMap;
use std::sync::Mutex;

/// 3. 平滑加权轮询负载均衡器 (Weighted Round-Robin - SWRR)
pub struct WeightedRoundRobinBalancer {
    state: Mutex<HashMap<String, i64>>,
}

impl WeightedRoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for WeightedRoundRobinBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for WeightedRoundRobinBalancer {
    fn choose(
        &self,
        instances: &[ServiceInstance],
        _ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
        if instances.is_empty() {
            return None;
        }

        let mut state = self.state.lock().unwrap();
        let mut total_weight = 0;
        let mut best = None;
        let mut best_weight = i64::MIN;

        for inst in instances {
            let key = format!("{}:{}", inst.ip, inst.port);
            let effective_weight = inst.weight as i64;

            let current_weight = state.entry(key.clone()).or_insert(0);
            *current_weight += effective_weight;
            total_weight += effective_weight;

            if *current_weight > best_weight {
                best_weight = *current_weight;
                best = Some((key, inst));
            }
        }

        if let Some((best_key, best_inst)) = best {
            if let Some(w) = state.get_mut(&best_key) {
                *w -= total_weight;
            }
            return Some(best_inst.clone());
        }

        Some(instances[0].clone())
    }
}
