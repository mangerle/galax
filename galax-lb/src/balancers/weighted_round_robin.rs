use crate::load_balancer::{LoadBalancer, fast_random};
use galax_discovery::ServiceInstance;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

/// 3. 平滑加权轮询负载均衡器 (Weighted Round-Robin - SWRR)
pub struct WeightedRoundRobinBalancer {
    state: Mutex<HashMap<String, i64>>,
    /// 全零权重回退用的伪随机索引(与 RoundRobin / WeightedRandom 保持一致)。
    index: AtomicUsize,
}

impl WeightedRoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            index: AtomicUsize::new(0),
        }
    }
}

impl Default for WeightedRoundRobinBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for WeightedRoundRobinBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }

        let mut state = self.state.lock();
        let mut total_weight = 0i64;
        let mut best = None;
        let mut best_weight = i64::MIN;

        for inst in instances {
            let key = inst.instance_id.clone();
            let effective_weight = inst.weight as i64;

            let current_weight = state.entry(key.clone()).or_insert(0);
            *current_weight += effective_weight;
            total_weight += effective_weight;

            if *current_weight > best_weight {
                best_weight = *current_weight;
                best = Some((key, inst));
            }
        }

        // 全零权重:所有实例 weight 均为 0 时 SWRR 退化为"永远选最后一个"。
        // 回退到均匀随机,与 WeightedRandomBalancer 的全零权重处理保持一致。
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len());
            return Some(instances[rand_idx].clone());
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
