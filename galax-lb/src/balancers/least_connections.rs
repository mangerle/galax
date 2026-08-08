use crate::load_balancer::{LoadBalancer, fast_random, new_random_state};
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 5. 最少连接数负载均衡器 (Least Connections)
pub struct LeastConnectionsBalancer {
    /// 平局随机采样状态(见 choose 的蓄水池平局处理)
    index: AtomicU64,
}

impl LeastConnectionsBalancer {
    pub fn new() -> Self {
        Self {
            index: new_random_state(),
        }
    }
}

impl Default for LeastConnectionsBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for LeastConnectionsBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }

        let mut best = None;
        let mut min_conns = usize::MAX;
        let mut tie_count = 0usize;

        for inst in instances {
            let conns = inst.active_conns.load(Ordering::Relaxed);
            if conns < min_conns {
                min_conns = conns;
                tie_count = 1;
                best = Some(inst);
            } else if conns == min_conns {
                // 平局蓄水池采样:第 tie_count 个平局者以 1/tie_count 概率替换
                // 当前选择。旧实现严格小于比较使全等计数时(新 LB 起步、健康
                // 检查门控的子集、发现刷新后的迁移)流量 100% 打向 instances[0],
                // 恰在最少连接数最被需要的场景失去负载均衡意义。
                tie_count += 1;
                if fast_random(&self.index, tie_count as u64) == 0 {
                    best = Some(inst);
                }
            }
        }

        best.cloned()
    }
}
