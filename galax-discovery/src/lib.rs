//! galax-discovery 模块提供服务发现抽象、多源组合实现、负载均衡轮询机制，
//! 以及基于 OnceCell 的懒加载和防惊群 (SingleFlight) 的负载均衡器注册表。

pub mod instance;
pub mod client;
pub mod static_impl;
pub mod nacos_impl;
pub mod composite_impl;
pub mod load_balancer;
pub mod registry;

pub use instance::ServiceInstance;
pub use client::DiscoveryClient;
pub use static_impl::StaticDiscoveryClient;
pub use nacos_impl::NacosDiscoveryClient;
pub use composite_impl::CompositeDiscoveryClient;
pub use load_balancer::ServiceLoadBalancer;
pub use registry::LoadBalancerRegistry;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_load_balancer_lazy_load_and_round_robin() {
        // 构建静态服务实例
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
                },
                ServiceInstance {
                    instance_id: "inst-2".to_string(),
                    service_name: "user-service".to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8082,
                    tags: vec!["v2".to_string()],
                    weight: 100,
                },
            ],
        );

        let static_client = StaticDiscoveryClient::new(static_config);
        let registry = LoadBalancerRegistry::new(Arc::new(static_client));

        // 并发获取，测试 SingleFlight
        let (lb1, lb2) = tokio::join!(
            registry.get_or_create_load_balancer("user-service"),
            registry.get_or_create_load_balancer("user-service")
        );

        let lb1 = lb1.unwrap();
        let lb2 = lb2.unwrap();
        
        // 验证返回的是同一个负载均衡器实例
        assert!(Arc::ptr_eq(&lb1, &lb2));

        // 测试不带 tag 轮询
        let choose1 = lb1.choose_instance(None).unwrap();
        let choose2 = lb1.choose_instance(None).unwrap();
        assert_ne!(choose1.instance_id, choose2.instance_id);

        // 测试带 tag 路由过滤
        let choose_v2 = lb1.choose_instance(Some("v2")).unwrap();
        assert_eq!(choose_v2.instance_id, "inst-2");
    }
}
