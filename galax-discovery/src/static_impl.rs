use crate::ServiceInstance;
use crate::client::{DiscoveryCallback, DiscoveryClient, InstanceSnapshot, SubscriptionToken};
use crate::hub::SubscriptionHub;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;

/// 本地静态服务发现客户端。从静态配置中获取实例。
pub struct StaticDiscoveryClient {
    /// 源唯一标识，对应 DiscoveryConfig 的 id
    id: String,
    instances: ArcSwap<HashMap<String, Vec<ServiceInstance>>>,
    /// 公共订阅管理中心
    hub: SubscriptionHub,
}

impl StaticDiscoveryClient {
    pub fn new(id: String, static_config: HashMap<String, Vec<ServiceInstance>>) -> Self {
        Self {
            id,
            instances: ArcSwap::new(Arc::new(static_config)),
            hub: SubscriptionHub::new(),
        }
    }

    /// 更新静态配置，并异步触发所有订阅该服务实例的回调刷新负载均衡器
    pub async fn update_config(&self, new_config: HashMap<String, Vec<ServiceInstance>>) {
        let new_config_arc = Arc::new(new_config);
        self.instances.store(new_config_arc.clone());

        let subs = self.hub.snapshot_all();
        for (svc_name, list) in subs {
            let snapshot: InstanceSnapshot = new_config_arc
                .get(&svc_name)
                .map(|v| v.iter().cloned().map(Arc::new).collect::<Vec<_>>())
                .unwrap_or_default()
                .into();
            for callback in list {
                callback(snapshot.clone());
            }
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

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let map = self.instances.load();
        if let Some(list) = map.get(service_name) {
            Ok(list.clone())
        } else {
            Ok(vec![])
        }
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let map = self.instances.load();
        Ok(map.keys().cloned().collect())
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        Ok(self.hub.subscribe(service_name, callback))
    }

    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        self.hub.unsubscribe(service_name, token);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DiscoveryClient;
    use parking_lot::Mutex;

    fn inst(id: &str, ip: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "order".to_string(),
            ip: ip.to_string(),
            port,
            weight: 100,
            metadata: HashMap::new(),
            active_conns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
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
    async fn unsubscribe_only_removes_matching_identity() {
        // 回归:驱逐的异步退订与懒加载新订阅并发时,退订旧句柄不得误删新订阅回调
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));

        let r1 = received.clone();
        let token1 = client
            .subscribe(
                "order",
                Arc::new(move |_| {
                    r1.lock().push("old".to_string());
                }),
            )
            .await
            .unwrap();
        let r2 = received.clone();
        let _token2 = client
            .subscribe(
                "order",
                Arc::new(move |_| {
                    r2.lock().push("new".to_string());
                }),
            )
            .await
            .unwrap();

        // 按旧句柄退订:只删旧回调,新订阅必须保留
        client.unsubscribe("order", &token1).await.unwrap();

        let mut new_cfg = sample_config();
        new_cfg.insert("order".to_string(), vec![inst("9", "10.0.0.9", 9090)]);
        client.update_config(new_cfg).await;

        let got = received.lock();
        assert_eq!(got.len(), 1, "旧订阅注销后不应再收到推送,新订阅必须保留");
        assert_eq!(got[0], "new");
    }

    #[tokio::test]
    async fn update_config_notifies_subscribers() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        client
            .subscribe(
                "order",
                Arc::new(move |insts| {
                    received_clone
                        .lock()
                        .push(insts.iter().map(|i| (**i).clone()).collect());
                }),
            )
            .await
            .unwrap();

        let mut new_cfg = sample_config();
        new_cfg.insert("order".to_string(), vec![inst("9", "10.0.0.9", 9090)]);
        client.update_config(new_cfg).await;

        let got = received.lock();
        assert_eq!(got.len(), 1, "订阅回调应被触发一次");
        assert_eq!(got[0].len(), 1);
        assert_eq!(got[0][0].instance_id, "9");
    }
}
