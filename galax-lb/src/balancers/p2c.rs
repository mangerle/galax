use crate::load_balancer::{LbContext, LoadBalancer};
use galax_discovery::ServiceInstance;
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};

/// P2C (Power of Two Choices) 负载均衡器
/// 结合了活跃连接数与权重进行两随机选优，采用数学上概率均等的无放回抽样模型，有效防止高并发下的“羊群效应”。
/// 决策策略（路径一）：最少连接数优先，连接数相同时对比权重，均相同时随机选择。
pub struct PowerOfTwoChoicesBalancer {
    index: AtomicUsize,
}

impl PowerOfTwoChoicesBalancer {
    pub fn new() -> Self {
        Self {
            index: AtomicUsize::new(0),
        }
    }
}

impl Default for PowerOfTwoChoicesBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerOfTwoChoicesBalancer {
    /// 零依赖的伪随机数生成器，在 [0, limit) 之间生成索引
    fn get_random(&self, limit: usize) -> usize {
        let idx = self.index.fetch_add(1, Ordering::Relaxed);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&idx, &mut hasher);
        (hasher.finish() as usize) % limit
    }
}

impl LoadBalancer for PowerOfTwoChoicesBalancer {
    fn choose(
        &self,
        instances: &[ServiceInstance],
        _ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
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

        // 4. 决策策略：最少连接数优先，连接数相同时对比权重
        if active_a < active_b {
            Some(inst_a.clone())
        } else if active_a > active_b {
            Some(inst_b.clone())
        } else {
            // 连接数相同，对比权重 PK
            if inst_a.weight > inst_b.weight {
                Some(inst_a.clone())
            } else if inst_a.weight < inst_b.weight {
                Some(inst_b.clone())
            } else {
                // 连权重都一样，随机选择一个
                if self.get_random(2) == 0 {
                    Some(inst_a.clone())
                } else {
                    Some(inst_b.clone())
                }
            }
        }
    }
}
