use crate::balancers::compare_weighted_load;
use crate::load_balancer::LoadBalancer;
use crate::rng::fast_random;
use galax_discovery::ServiceInstance;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// 6. P2C (Power of Two Choices) 负载均衡器
///
/// 结合了活跃连接数与权重进行两随机选优，采用数学上概率均等的无放回抽样模型，有效防止高并发下的“羊群效应”。
/// 决策策略：按归一化加权负载 `active_conns / weight` 择优，负载相同时随机选择。
pub struct PowerOfTwoChoicesBalancer;

impl PowerOfTwoChoicesBalancer {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PowerOfTwoChoicesBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerOfTwoChoicesBalancer {
    /// 零锁线程局部伪随机数生成器，在 [0, limit) 之间生成索引
    fn get_random(&self, limit: usize) -> usize {
        fast_random(limit as u64) as usize
    }
}

impl LoadBalancer for PowerOfTwoChoicesBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        if instances.len() == 1 {
            return Some(instances[0].clone());
        }

        let limit = instances.len();

        // 1. 第一次选择：在 0..N 中随机选一个
        let idx_a = self.get_random(limit);

        // 2. 第二次选择：在 0..N-1 中随机选一个偏移
        let offset = self.get_random(limit - 1);

        // 3. 映射：绕过 idx_a，确保 idx_b 绝对不等于 idx_a 且概率完全均等
        let idx_b = if offset >= idx_a { offset + 1 } else { offset };

        let inst_a = &instances[idx_a];
        let inst_b = &instances[idx_b];

        let active_a = inst_a.active_conns.load(Ordering::Relaxed);
        let active_b = inst_b.active_conns.load(Ordering::Relaxed);

        // 4. 按归一化加权负载择优（active_conns / weight）
        match compare_weighted_load(active_a, inst_a.weight, active_b, inst_b.weight) {
            CmpOrdering::Less => Some(inst_a.clone()),
            CmpOrdering::Greater => Some(inst_b.clone()),
            CmpOrdering::Equal => {
                if self.get_random(2) == 0 {
                    Some(inst_a.clone())
                } else {
                    Some(inst_b.clone())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn inst(id: &str, active: usize, weight: u32) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight,
            active_conns: Arc::new(AtomicUsize::new(active)),
        })
    }

    #[test]
    fn test_p2c_prefers_lower_weighted_load_when_conns_differ() {
        let lb = PowerOfTwoChoicesBalancer::new();
        // A: 15 conns / weight 300 = 0.05; B: 10 conns / weight 100 = 0.10
        // A 负载更低，应稳定选中 A
        let a = inst("a", 15, 300);
        let b = inst("b", 10, 100);
        let list = vec![a, b];
        for _ in 0..50 {
            assert_eq!(lb.choose(&list).unwrap().instance_id, "a");
        }
    }

    #[test]
    fn test_p2c_avoids_zero_weight_when_positive_exists() {
        let lb = PowerOfTwoChoicesBalancer::new();
        let a = inst("a", 0, 0);
        let b = inst("b", 100, 1);
        let list = vec![a, b];
        for _ in 0..50 {
            assert_eq!(lb.choose(&list).unwrap().instance_id, "b");
        }
    }
}
