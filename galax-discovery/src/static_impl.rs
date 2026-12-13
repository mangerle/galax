use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use tokio::sync::watch;

use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::hub::WatchHub;
use crate::{DiscoveryResult, ServiceInstance};

/// 本地静态服务发现客户端。从静态配置中获取实例。
pub struct StaticDiscoveryClient {
    /// 源唯一标识，对应 `DiscoveryConfig` 的 `id`
    id: String,
    /// 直接存储不可变 `InstanceSnapshot`，`watch_service` / `update_config` 推送降为 O(1) 引用计数克隆。
    instances: ArcSwap<HashMap<String, InstanceSnapshot>>,
    /// 公共 watch 通道管理中心
    hub: WatchHub,
}

impl StaticDiscoveryClient {
    pub fn new(id: String, static_config: HashMap<String, Vec<ServiceInstance>>) -> Self {
        Self {
            id,
            instances: ArcSwap::new(Arc::new(Self::into_snapshot_map(static_config))),
            hub: WatchHub::new(),
        }
    }

    fn into_snapshot_map(
        raw: HashMap<String, Vec<ServiceInstance>>,
    ) -> HashMap<String, InstanceSnapshot> {
        raw.into_iter()
            .map(|(k, v)| {
                let snap: InstanceSnapshot = v.into_iter().map(Arc::new).collect::<Vec<_>>().into();
                (k, snap)
            })
            .collect()
    }

    fn snapshot_for(
        map: &HashMap<String, InstanceSnapshot>,
        service_name: &str,
    ) -> InstanceSnapshot {
        map.get(service_name)
            .cloned()
            .unwrap_or_else(|| Arc::from([]))
    }

    /// 更新静态配置，并通过 `watch` 通道推送变更至所有活跃订阅者。
    pub async fn update_config(&self, new_config: HashMap<String, Vec<ServiceInstance>>) {
        let new_config_arc = Arc::new(Self::into_snapshot_map(new_config));
        self.instances.store(new_config_arc.clone());

        for svc_name in self.hub.active_services() {
            let snapshot = Self::snapshot_for(&new_config_arc, &svc_name);
            self.hub.publish(&svc_name, snapshot);
        }
    }
}

#[async_trait]
impl DiscoveryClient for StaticDiscoveryClient {
    fn client_name(&self) -> &str {
        "Static"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn dispose(&self) -> DiscoveryResult<()> {
        self.hub.clear();
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        let map = self.instances.load();
        Ok(map
            .get(service_name)
            .map(|snap| snap.iter().map(|inst| (**inst).clone()).collect())
            .unwrap_or_default())
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        let map = self.instances.load();
        Ok(map.keys().cloned().collect())
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        let map = self.instances.load();
        let initial = Self::snapshot_for(&map, service_name);
        Ok(self.hub.watch(service_name, initial))
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        self.hub.unwatch(service_name);
        Ok(())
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
        let mut m = HashMap::new();
        m.insert(
            "order".to_string(),
            vec![inst("1", "10.0.0.1", 8080), inst("2", "10.0.0.2", 8080)],
        );
        m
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
        let mut svcs = client.get_services().await.unwrap();
        svcs.sort();
        assert_eq!(svcs, vec!["order".to_string()]);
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

        let mut new_cfg = sample_config();
        new_cfg.insert("order".to_string(), vec![inst("9", "10.0.0.9", 9090)]);
        client.update_config(new_cfg).await;

        rx2.changed().await.unwrap();
        let snap = rx2.borrow().clone();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].instance_id, "9");

        drop(rx2);
        client.unwatch_service("order").await.unwrap();
        assert!(client.hub.active_services().is_empty());
    }
}
