use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::{ServiceNamePolicy, ServiceScope, SourceCore, SourceIngest, SourceSpec};
use crate::{DiscoveryResult, ServiceInstance};

/// 本地静态服务发现客户端。从静态配置中获取实例。
///
/// 实例缓存、watch 广播与差异推送全部委托给 [`SourceCore`]，本类型只负责
/// 静态配置入口与首次载入。
pub struct StaticDiscoveryClient {
    pub(crate) core: Arc<SourceCore>,
}

impl StaticDiscoveryClient {
    /// 以静态配置构造客户端。
    pub fn new(id: String, static_config: HashMap<String, Vec<ServiceInstance>>) -> Self {
        Self {
            core: SourceCore::new(SourceSpec {
                id,
                name: "Static",
                scope: ServiceScope::All,
                normalizer: ServiceNamePolicy::Identity,
                ingest: SourceIngest::Manual(static_config),
            }),
        }
    }

    /// 更新静态配置，并仅向实例实际变化的活跃订阅者推送。
    pub async fn update_config(&self, new_config: HashMap<String, Vec<ServiceInstance>>) {
        self.core.apply_all(new_config);
    }
}

#[async_trait]
impl DiscoveryQuery for StaticDiscoveryClient {
    fn client_name(&self) -> &str {
        self.core.client_name()
    }

    fn client_id(&self) -> &str {
        self.core.client_id()
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        self.core.get_instances(service_name).await
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        self.core.get_services().await
    }
}

#[async_trait]
impl DiscoveryClient for StaticDiscoveryClient {
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.core.dispose().await
    }

    fn supports_service(&self, service_name: &str) -> bool {
        self.core.supports_service(service_name)
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        self.core.watch_service(service_name).await
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        self.core.unwatch_service(service_name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DiscoveryClient;

    fn inst(id: &str, ip: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "order".to_string(),
            ip: ip.to_string(),
            port,
            weight: 100,
            metadata: HashMap::new(),
            sni_host: None,
        }
    }

    fn sample_config() -> HashMap<String, Vec<ServiceInstance>> {
        let mut map = HashMap::new();
        map.insert(
            "order".to_string(),
            vec![inst("1", "10.0.0.1", 8080), inst("2", "10.0.0.2", 8080)],
        );
        map
    }

    #[tokio::test]
    async fn get_instances_returns_known_service() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let insts = client.get_instances("order").await.unwrap();
        assert_eq!(insts.len(), 2);
    }

    #[tokio::test]
    async fn get_instances_empty_for_unknown_service() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let insts = client.get_instances("missing").await.unwrap();
        assert!(insts.is_empty());
    }

    #[tokio::test]
    async fn get_services_lists_keys() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let mut services = client.get_services().await.unwrap();
        services.sort();
        assert_eq!(services, vec!["order".to_string()]);
    }

    #[tokio::test]
    async fn client_id_and_name() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        assert_eq!(client.client_id(), "s1");
        assert_eq!(client.client_name(), "Static");
    }

    #[tokio::test]
    async fn watch_service_notifies_on_update_and_handles_drop() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let rx1 = client.watch_service("order").await.unwrap();
        let mut rx2 = client.watch_service("order").await.unwrap();
        assert_eq!(rx1.borrow().len(), 2);

        drop(rx1);

        let mut new_config = sample_config();
        new_config.insert("order".to_string(), vec![inst("9", "10.0.0.9", 9090)]);
        client.update_config(new_config).await;

        rx2.changed().await.unwrap();
        let snapshot = rx2.borrow().clone();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].instance_id, "9");

        drop(rx2);
        client.unwatch_service("order").await.unwrap();
        assert!(client.core.hub.active_services().is_empty());
    }

    #[tokio::test]
    async fn update_with_unchanged_config_does_not_notify() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let mut rx = client.watch_service("order").await.unwrap();
        client.update_config(sample_config()).await;

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), rx.changed())
                .await
                .is_err(),
            "内容未变化时不得重复推送"
        );
    }
}
