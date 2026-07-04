use arc_swap::ArcSwap;
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use crate::balancers::{
    LeastConnectionsBalancer, PowerOfTwoChoicesBalancer, RandomBalancer, RoundRobinBalancer,
    WeightedRandomBalancer, WeightedRoundRobinBalancer,
};

/// 负载均衡算法上下文
#[derive(Clone, Debug, Default)]
pub struct LbContext {
    /// 通用的路由/分发键。无论是客户端 IP、还是 Cookie，
    /// 都是由路由层提前提取出字符串，以该字段传递给负载均衡器。
    pub routing_key: Option<String>,
}

/// 负载均衡算法接口
pub trait LoadBalancer: Send + Sync {
    /// 纯策略选择：从传入的可用实例切片中挑选一个
    fn choose(
        &self,
        instances: &[ServiceInstance],
        ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance>;
}

/// 负载均衡策略枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LbPolicy {
    RoundRobin,
    Random,
    WeightedRoundRobin,
    WeightedRandom,
    LeastConnections,
    P2c,
}

impl LbPolicy {
    /// 将策略名称解析为 [`LbPolicy`]。
    ///
    /// 合法值(大小写不敏感)及别名:
    /// - `round_robin`
    /// - `random`
    /// - `weighted_round_robin`(别名 `wrr`)
    /// - `weighted_random`(别名 `wr`、`weight`)
    /// - `least_connections`(别名 `least_conn`、`lc`)
    /// - `p2c`(别名 `power_of_two_choices`)
    ///
    /// 未知名称返回 `None`,由调用方决定告警与回落策略,
    /// 避免「拼错策略名静默生效 round_robin」的排坑灾难。
    pub fn from_policy_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "round_robin" => Some(Self::RoundRobin),
            "random" => Some(Self::Random),
            "weighted_round_robin" | "wrr" => Some(Self::WeightedRoundRobin),
            "weighted_random" | "wr" | "weight" => Some(Self::WeightedRandom),
            "least_connections" | "least_conn" | "lc" => Some(Self::LeastConnections),
            "p2c" | "power_of_two_choices" => Some(Self::P2c),
            _ => None,
        }
    }
}

// ==================== 单个服务的负载均衡器容器 ====================

/// 单个服务的负载均衡器。内部包含实例列表的原子缓存以及具体的策略算法。
pub struct ServiceLoadBalancer {
    service_name: String,
    instances: ArcSwap<Vec<ServiceInstance>>,
    balancer: Arc<dyn LoadBalancer>,
}

impl ServiceLoadBalancer {
    pub fn new(
        service_name: String,
        initial_instances: Vec<ServiceInstance>,
        policy: LbPolicy,
    ) -> Self {
        let balancer: Arc<dyn LoadBalancer> = match policy {
            LbPolicy::Random => Arc::new(RandomBalancer {
                index: AtomicUsize::new(0),
            }),
            LbPolicy::WeightedRoundRobin => Arc::new(WeightedRoundRobinBalancer::new()),
            LbPolicy::WeightedRandom => Arc::new(WeightedRandomBalancer {
                index: AtomicUsize::new(0),
            }),
            LbPolicy::LeastConnections => Arc::new(LeastConnectionsBalancer),
            LbPolicy::P2c => Arc::new(PowerOfTwoChoicesBalancer::new()),
            LbPolicy::RoundRobin => Arc::new(RoundRobinBalancer::new()),
        };

        Self {
            service_name,
            instances: ArcSwap::new(Arc::new(initial_instances)),
            balancer,
        }
    }

    pub fn get_all_instances(&self) -> Vec<ServiceInstance> {
        (**self.instances.load()).clone()
    }

    pub fn update_instances(&self, new_instances: Vec<ServiceInstance>) {
        log::info!(
            "服务 {} 的实例列表已刷新，数量: {}",
            self.service_name,
            new_instances.len()
        );
        self.instances.store(Arc::new(new_instances));
    }

    pub fn choose(
        &self,
        candidates: &[ServiceInstance],
        ctx: Option<&LbContext>,
    ) -> Option<ServiceInstance> {
        self.balancer.choose(candidates, ctx)
    }
}
