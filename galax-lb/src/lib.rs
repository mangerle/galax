pub mod balancers;
pub mod load_balancer;
pub mod registry;

pub use load_balancer::{ServiceLoadBalancer, LbContext, LoadBalancer, LbPolicy};
pub use registry::LoadBalancerRegistry;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use galax_discovery::{ServiceInstance, StaticDiscoveryClient};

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
                    tags: vec!["v1".to_string()],
                    weight: 100,
                    active_conns: Default::default(),
                },
                ServiceInstance {
                    instance_id: "inst-2".to_string(),
                    service_name: "user-service".to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8082,
                    tags: vec!["v2".to_string()],
                    weight: 100,
                    active_conns: Default::default(),
                },
            ],
        );

        let static_client = StaticDiscoveryClient::new(static_config);
        let registry = LoadBalancerRegistry::new(HashMap::new());
        registry.set_discovery_client(Arc::new(static_client));

        let (lb1, lb2) = tokio::join!(
            registry.get_or_create_load_balancer("user-service"),
            registry.get_or_create_load_balancer("user-service")
        );

        let lb1 = lb1.unwrap();
        let lb2 = lb2.unwrap();
        
        assert!(Arc::ptr_eq(&lb1, &lb2));

        let mut instances = lb1.get_all_instances();
        let choose1 = lb1.choose(&instances, None).unwrap();
        let choose2 = lb1.choose(&instances, None).unwrap();
        assert_ne!(choose1.instance_id, choose2.instance_id);

        instances.retain(|inst| inst.tags.contains(&"v2".to_string()));
        let choose_v2 = lb1.choose(&instances, None).unwrap();
        assert_eq!(choose_v2.instance_id, "inst-2");
    }
}
