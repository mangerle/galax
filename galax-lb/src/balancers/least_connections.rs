use crate::balancers::compare_weighted_load;
use crate::load_balancer::LoadBalancer;
use crate::rng::fast_random;
use galax_discovery::ServiceInstance;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// 5. 加权最少连接数负载均衡器 (Weighted Least Connections)
pub struct LeastConnectionsBalancer;

impl LeastConnectionsBalancer {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LeastConnectionsBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for LeastConnectionsBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        let mut iter = instances.iter();
        let first = iter.next()?;

        let mut best = first;
        let mut best_conns = first.active_conns.load(Ordering::Relaxed);
        let mut tie_count = 1usize;

        for inst in iter {
            let conns = inst.active_conns.load(Ordering::Relaxed);
            match compare_weighted_load(conns, inst.weight, best_conns, best.weight) {
                CmpOrdering::Less => {
                    best = inst;
                    best_conns = conns;
                    tie_count = 1;
                }
                CmpOrdering::Equal => {
                    // 平局蓄水池采样:第 tie_count 个平局者以 1/tie_count 概率替换当前选择
                    tie_count += 1;
                    if fast_random(tie_count as u64) == 0 {
                        best = inst;
                        best_conns = conns;
                    }
                }
                CmpOrdering::Greater => {}
            }
        }

        Some(best.clone())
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
    fn test_least_connections_respects_weights() {
        let lb = LeastConnectionsBalancer::new();
        // A: 20 conns / 400 = 0.05; B: 10 conns / 100 = 0.10; C: 0 conns / 0 (权重0)
        let list = vec![inst("c", 0, 0), inst("b", 10, 100), inst("a", 20, 400)];
        assert_eq!(lb.choose(&list).unwrap().instance_id, "a");
    }

    #[test]
    fn test_least_connections_zero_conns_tie_break_distributes() {
        let lb = LeastConnectionsBalancer::new();
        let list = vec![inst("a", 0, 100), inst("b", 0, 100), inst("c", 0, 100)];
        let mut counts = std::collections::HashMap::new();
        for _ in 0..300 {
            *counts
                .entry(lb.choose(&list).unwrap().instance_id.clone())
                .or_insert(0usize) += 1;
        }
        assert_eq!(counts.len(), 3, "等权零连接平局时应均匀覆盖所有实例");
    }
}
