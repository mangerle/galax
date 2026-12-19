mod compiled;
mod error;
mod health_check;
mod metrics;
pub mod node;
pub mod registry;
mod rng;
pub mod service_lb;

pub use compiled::CompiledBackendSet;
pub use compiled::selector::ShardedCursor;
pub use error::{LoadBalancerRegistryError, LoadBalancerRegistryResult};
pub use galax_model::LbPolicy;
pub use health_check::{HealthProbe, HealthProbeFactory, ProbeFuture};
pub use metrics::LoadBalancerMetrics;
pub use node::{InFlightGuard, LbNode};
pub use registry::LoadBalancerRegistry;
pub use service_lb::ServiceLoadBalancer;

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::{DiscoveryClient, ServiceInstance, StaticDiscoveryClient};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_load_balancer_lazy_load_and_round_robin() {
        let mut static_config = HashMap::new();
        static_config.insert(
            "user-service".to_string(),
            vec![
                ServiceInstance {
                    instance_id: "inst-1".to_string(),
                    service_name: "user-service".to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8081,
                    metadata: HashMap::from([("version".to_string(), "v1".to_string())]),
                    weight: 100,
                    sni_host: None,
                },
                ServiceInstance {
                    instance_id: "inst-2".to_string(),
                    service_name: "user-service".to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8082,
                    metadata: HashMap::from([("version".to_string(), "v2".to_string())]),
                    weight: 100,
                    sni_host: None,
                },
            ],
        );

        let static_client = StaticDiscoveryClient::new("test-static".to_string(), static_config);
        let registry = LoadBalancerRegistry::default();
        registry.set_discovery_client(Arc::new(static_client) as Arc<dyn DiscoveryClient>);

        let (lb1, lb2) = tokio::join!(
            registry.get_or_create_load_balancer("user-service"),
            registry.get_or_create_load_balancer("user-service")
        );

        let lb1 = lb1.unwrap();
        let lb2 = lb2.unwrap();
        assert!(Arc::ptr_eq(&lb1, &lb2));
        assert!(registry.get_ready("user-service").is_some());

        let (choose1, _) = lb1.select_primary(None).unwrap();
        let (choose2, _) = lb1.select_primary(None).unwrap();
        assert_ne!(choose1.instance.instance_id, choose2.instance.instance_id);

        let compiled = lb1.healthy_nodes();
        let v2_indices: Vec<usize> = compiled
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.instance
                    .metadata
                    .get("version")
                    .is_some_and(|v| v == "v2")
            })
            .map(|(idx, _)| idx)
            .collect();
        let choose_v2 = compiled.choose_by_indices(&v2_indices, None).unwrap();
        assert_eq!(choose_v2.instance.instance_id, "inst-2");
    }
}
