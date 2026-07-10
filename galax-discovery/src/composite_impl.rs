use crate::client::DiscoveryClient;
use crate::instance::ServiceInstance;
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Arc;

/// 复合服务发现客户端，支持本地配置与动态注册中心的多源共存。
pub struct CompositeDiscoveryClient {
    clients: Vec<Box<dyn DiscoveryClient>>,
}

impl CompositeDiscoveryClient {
    pub fn new(clients: Vec<Box<dyn DiscoveryClient>>) -> Self {
        Self { clients }
    }
}

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let mut all_instances = Vec::new();
        let mut seen_ids = HashSet::new();

        // 依次查询各客户端，并根据 instance_id 进行去重
        for client in &self.clients {
            match client.get_instances(service_name).await {
                Ok(instances) => {
                    for inst in instances {
                        if seen_ids.insert(inst.instance_id.clone()) {
                            all_instances.push(inst);
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 {} 获取服务 {} 失败: {:?}",
                        client.client_name(),
                        service_name,
                        e
                    );
                }
            }
        }
        Ok(all_instances)
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let mut all_services = HashSet::new();
        for client in &self.clients {
            match client.get_services().await {
                Ok(services) => {
                    for svc in services {
                        all_services.insert(svc);
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 {} 获取服务列表失败: {:?}",
                        client.client_name(),
                        e
                    );
                }
            }
        }
        Ok(all_services.into_iter().collect())
    }

    /// 重写:遍历子客户端,以每个服务首次出现的子客户端名称标记其来源类型,
    /// 使控制台能在多源共存时区分单服务的发现来源(Static/Nacos)。
    async fn get_services_with_source(&self) -> Result<Vec<(String, String)>> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for client in &self.clients {
            if let Ok(services) = client.get_services().await {
                for svc in services {
                    if seen.insert(svc.clone()) {
                        result.push((svc, client.client_name().to_string()));
                    }
                }
            }
        }
        Ok(result)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        use futures::future::join_all;
        use std::sync::Mutex as StdMutex;
        use tokio::time::{Duration, timeout};

        let clients_len = self.clients.len();
        let cache = Arc::new(StdMutex::new(vec![Vec::new(); clients_len]));

        // 1. 并发并行拉取所有子客户端的初始实例列表，并增加 1 秒超时防阻塞保护
        let futures: Vec<_> = self
            .clients
            .iter()
            .map(|client| {
                let svc = service_name.to_string();
                async move {
                    match timeout(Duration::from_secs(1), client.get_instances(&svc)).await {
                        Ok(Ok(insts)) => insts,
                        _ => vec![],
                    }
                }
            })
            .collect();

        let initial_lists = join_all(futures).await;

        // 2. 极速写入同步 cache
        {
            let mut guard = cache.lock().unwrap();
            for (idx, list) in initial_lists.into_iter().enumerate() {
                guard[idx] = list;
            }
        }

        // 3. 循环注册订阅变动通知
        for (idx, client) in self.clients.iter().enumerate() {
            let cache_clone = cache.clone();
            let callback_clone = callback.clone();
            let idx_val = idx;

            let sub_callback = Arc::new(move |new_insts: Vec<ServiceInstance>| {
                // 使用标准同步锁，无任何 async 挂起及内存分配开销，0 协程调度延迟
                let mut guard = cache_clone.lock().unwrap();
                guard[idx_val] = new_insts;

                // 极速合并所有子客户端的实例并去重
                let mut merged_instances = Vec::new();
                let mut merged_seen_ids = HashSet::new();
                for list in guard.iter() {
                    for inst in list {
                        if merged_seen_ids.insert(inst.instance_id.clone()) {
                            merged_instances.push(inst.clone());
                        }
                    }
                }
                drop(guard);

                // 在当前执行线程内直接触发回调更新负载均衡器缓存
                callback_clone(merged_instances);
            });

            if let Err(e) = client.subscribe(service_name, sub_callback).await {
                log::warn!(
                    "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
            }
        }

        Ok(())
    }
}
