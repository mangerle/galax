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

        // 2. 遍历触发所有已注册该服务的回调函数
        let subs = self.subscribers.lock().await;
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
}
