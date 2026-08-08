use crate::load_balancer::{LoadBalancer, fast_random, new_random_state};
use galax_discovery::ServiceInstance;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// 3. 平滑加权轮询负载均衡器 (Weighted Round-Robin - SWRR)
pub struct WeightedRoundRobinBalancer {
    state: Mutex<HashMap<String, i64>>,
    /// 全零权重回退用的伪随机索引:须用 [`new_random_state`] 独立种子,
    /// 否则所有 WRR 实例从 0 起步会产出完全相同的回退调度序列
    /// (见 [`new_random_state`] 文档:从 0 起步的可预测性问题)。
    index: AtomicU64,
}

impl WeightedRoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            index: new_random_state(),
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

        // 状态表随实例增删可能残留已下线实例的 current_weight:一方面无界增长
        // (实例 churn 时内存泄漏),另一方面实例短暂下线后恢复时残留正余额会
        // 连续多轮被选中,造成流量尖峰。表大于当前实例数即修剪(实例数就是
        // 表的上界;含插件过滤子集场景——10 取 9 时若仍按 2× 阈值,被过滤
        // 实例的余额会冻结,重新入池后连续霸榜)。
        if state.len() > instances.len() {
            let live: std::collections::HashSet<&str> =
                instances.iter().map(|i| i.instance_id.as_str()).collect();
            state.retain(|k, _| live.contains(k.as_str()));
        }

        let mut total_weight = 0i64;
        let mut best: Option<usize> = None;
        let mut best_weight = i64::MIN;

        // 零克隆热路径:SWRR 状态表键为 instance_id,entry API 需要 owned key,
        // 每实例每请求 clone 一次 String(实例上千时是热路径显著开销)。
        // 先 get_mut 命中(稳定实例集下绝大多数请求全命中)零分配;
        // 仅 miss(新实例首轮)时才 insert 克隆。
        for (idx, inst) in instances.iter().enumerate() {
            let key = inst.instance_id.as_str();
            let effective_weight = inst.weight as i64;

            let current_weight = match state.get_mut(key) {
                Some(w) => {
                    *w += effective_weight;
                    *w
                }
                None => {
                    state.insert(inst.instance_id.clone(), effective_weight);
                    effective_weight
                }
            };
            total_weight += effective_weight;

            if current_weight > best_weight {
                best_weight = current_weight;
                best = Some(idx);
            }
        }

        // 全零权重:所有实例 weight 均为 0 时 SWRR 退化为"永远选最后一个"。
        // 回退到均匀随机,与 WeightedRandomBalancer 的全零权重处理保持一致。
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len() as u64);
            return Some(instances[rand_idx].clone());
        }

        if let Some(idx) = best {
            let key = instances[idx].instance_id.as_str();
            if let Some(w) = state.get_mut(key) {
                *w -= total_weight;
            }
            return Some(instances[idx].clone());
        }

        Some(instances[0].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::ServiceInstance;

    fn instance(id: &str) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight: 100,
            active_conns: Default::default(),
        })
    }

    #[test]
    fn test_state_prunes_stale_instances() {
        // 回归:状态表从不清理,实例 churn 时无界增长;且残留正余额的实例
        // 短暂下线后恢复会连续霸榜。修剪后旧 key 应被移除。
        let lb = WeightedRoundRobinBalancer::new();
        let ab = vec![instance("a"), instance("b")];
        for _ in 0..20 {
            lb.choose(&ab);
        }
        assert_eq!(lb.state.lock().len(), 2);

        // 实例换成 c:首次 choose 时表(2)大于当前实例数(1)即触发修剪,
        // a/b 被清掉后插入 c
        let c = vec![instance("c")];
        lb.choose(&c);
        lb.choose(&c);
        let state = lb.state.lock();
        assert_eq!(state.len(), 1, "已下线实例 a/b 的残留状态应被修剪");
        assert!(state.contains_key("c"));
    }
}
