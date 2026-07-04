use crate::load_balancer::{LbContext, LoadBalancer};
use galax_discovery::ServiceInstance;
use std::sync::atomic::Ordering;

/// 5. 最少连接数负载均衡器 (Least Connections)
pub struct LeastConnectionsBalancer;

impl LoadBalancer for LeastConnectionsBalancer {
    fn choose(
        &self,
        instances: &[ServiceInstance],
        _ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
        if instances.is_empty() {
            return None;
        }

        let mut best = None;
        let mut min_conns = usize::MAX;

        for inst in instances {
            let conns = inst.active_conns.load(Ordering::Relaxed);
            if conns < min_conns {
                min_conns = conns;
                best = Some(inst);
            }
        }

        best.cloned()
    }
}
