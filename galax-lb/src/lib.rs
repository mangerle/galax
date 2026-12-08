mod balancers;
mod health_check;
pub mod load_balancer;
mod metrics;
pub mod registry;
mod rng;

pub use galax_common::LbPolicy;
pub use load_balancer::{LoadBalancer, ServiceLoadBalancer};
pub use registry::LoadBalancerRegistry;

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::{
        CompositeDiscoveryClient, DiscoveryClient, ServiceInstance, StaticDiscoveryClient,
    };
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
                    active_conns: Default::default(),
                },
                ServiceInstance {
                    instance_id: "inst-2".to_string(),
                    service_name: "user-service".to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8082,
                    metadata: HashMap::from([("version".to_string(), "v2".to_string())]),
                    weight: 100,
                    active_conns: Default::default(),
                },
            ],
        );

        let static_client = StaticDiscoveryClient::new("test-static".to_string(), static_config);
        let registry = LoadBalancerRegistry::default();
        registry.set_discovery_client(Arc::new(CompositeDiscoveryClient::new(vec![Arc::new(
            static_client,
        )
            as Arc<dyn DiscoveryClient>])));

        let (lb1, lb2) = tokio::join!(
            registry.get_or_create_load_balancer("user-service"),
            registry.get_or_create_load_balancer("user-service")
        );

        let lb1 = lb1.unwrap();
        let lb2 = lb2.unwrap();

        assert!(Arc::ptr_eq(&lb1, &lb2));

        let mut instances = (*lb1.all_instances()).clone();
        let choose1 = lb1.choose(&instances).unwrap();
        let choose2 = lb1.choose(&instances).unwrap();
        assert_ne!(choose1.instance_id, choose2.instance_id);

        instances.retain(|inst| {
            inst.metadata
                .get("version")
                .map(|v| v.as_str() == "v2")
                .unwrap_or(false)
        });
        let choose_v2 = lb1.choose(&instances).unwrap();
        assert_eq!(choose_v2.instance_id, "inst-2");
    }
}
