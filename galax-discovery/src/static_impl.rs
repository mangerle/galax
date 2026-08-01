use crate::ServiceInstance;
use crate::client::DiscoveryClient;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex as TokioMutex;

type DiscoveryCallback = Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>;

/// 本地静态服务发现客户端。从静态配置中获取实例。
pub struct StaticDiscoveryClient {
    /// 源唯一标识，对应 DiscoveryConfig 的 id
    id: String,
    instances: ArcSwap<HashMap<String, Vec<ServiceInstance>>>,
    /// 保存静态配置变更的订阅者回调列表
    subscribers: TokioMutex<HashMap<String, Vec<DiscoveryCallback>>>,
}

impl StaticDiscoveryClient {
    pub fn new(id: String, static_config: HashMap<String, Vec<ServiceInstance>>) -> Self {
        Self {
            id,
            instances: ArcSwap::new(Arc::new(static_config)),
            subscribers: TokioMutex::new(HashMap::new()),
        }
    }

    /// 更新静态配置，并异步触发所有订阅该服务实例的回调刷新负载均衡器
    pub async fn update_config(&self, new_config: HashMap<String, Vec<ServiceInstance>>) {
        let new_config_arc = Arc::new(new_config);
        // 1. 原子替换本地实例缓存，克隆 new_config_arc 仅增加引用计数，规避大 HashMap 深拷贝
        self.instances.store(new_config_arc.clone());

        // 2. 快照订阅者列表(Arc clone 仅增引用计数)后释放锁再调回调:
        //    避免持锁执行回调阻塞并发 subscribe,或回调反向调用 subscribe 自死锁。
        let subs: HashMap<String, Vec<DiscoveryCallback>> = {
            let guard = self.subscribers.lock().await;
            guard.clone()
        };
        for (svc_name, list) in subs.iter() {
            let current_instances = new_config_arc.get(svc_name).cloned().unwrap_or_default();
            for callback in list {
                callback(current_instances.clone());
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
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        let mut subs = self.subscribers.lock().await;
        subs.entry(service_name.to_string())
            .or_default()
            .push(callback);
        Ok(())
    }

    async fn unsubscribe(&self, service_name: &str) -> Result<()> {
        let mut subs = self.subscribers.lock().await;
        subs.remove(service_name);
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
    async fn update_config_notifies_subscribers() {
        let client = StaticDiscoveryClient::new("s1".to_string(), sample_config());
        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        client
            .subscribe(
                "order",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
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
