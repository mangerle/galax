use crate::ServiceInstance;
use crate::client::DiscoveryClient;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// 单源实例拉取超时:防止慢/挂死的子客户端阻塞 [`CompositeDiscoveryClient::get_instances`]
/// 与 `subscribe` 初始拉取。取值 1s,可用性优先--单源超时不影响其他源并发返回。
const INSTANCE_FETCH_TIMEOUT: Duration = Duration::from_secs(1);

/// 复合服务发现客户端,支持本地配置与动态注册中心的多源共存。
///
/// 子客户端列表以 `ArcSwap<Vec<Arc<dyn DiscoveryClient>>>` 持有,支持运行期通过
/// [`add_client`](Self::add_client) / [`remove_client`](Self::remove_client) 动态增删,
/// 配合 ConfigStore 的 `DiscoverySource*` 事件实现服务发现源的热更新。
pub struct CompositeDiscoveryClient {
    clients: ArcSwap<Vec<Arc<dyn DiscoveryClient>>>,
}

impl CompositeDiscoveryClient {
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self {
            clients: ArcSwap::new(Arc::new(clients)),
        }
    }

    /// 运行期新增子客户端;若 id 已存在则视为更新(先移除旧的再压入新的)。
    pub fn add_client(&self, client: Arc<dyn DiscoveryClient>) {
        self.clients.rcu(|existing| {
            let mut next: Vec<Arc<dyn DiscoveryClient>> = (**existing).clone();
            next.retain(|c| c.client_id() != client.client_id());
            next.push(client.clone());
            Arc::new(next)
        });
    }

    /// 运行期按 id 移除子客户端,并对其执行 [`DiscoveryClient::dispose`]。
    /// 返回是否找到并移除。
    pub async fn remove_client(&self, id: &str) -> bool {
        // 1. 先取出目标 client 的 Arc clone(用于后续 dispose)
        let target = {
            let current = self.clients.load_full();
            current.iter().find(|c| c.client_id() == id).cloned()
        };
        let target = match target {
            Some(c) => c,
            None => return false,
        };

        // 2. 从列表移除
        self.clients.rcu(|existing| {
            let next: Vec<Arc<dyn DiscoveryClient>> = (*existing)
                .iter()
                .filter(|c| c.client_id() != id)
                .cloned()
                .collect();
            Arc::new(next)
        });

        // 3. 优雅释放(断连/注销订阅)
        if let Err(e) = target.dispose().await {
            log::warn!("服务发现客户端 [id={}] 销毁失败: {:?}", id, e);
        }
        true
    }

    /// 返回当前所有子客户端的 id 列表。
    pub fn client_ids(&self) -> Vec<String> {
        self.clients
            .load_full()
            .iter()
            .map(|c| c.client_id().to_string())
            .collect()
    }
}

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    fn client_id(&self) -> &str {
        "composite"
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let clients = self.clients.load_full();
        if clients.is_empty() {
            return Ok(Vec::new());
        }

        // 并发拉取各子客户端(与 subscribe 初始拉取一致),单源 INSTANCE_FETCH_TIMEOUT 超时
        // 防阻塞:慢/挂死的源不拖累其他源。超时与错误均计为该源失败,全部失败时聚合返回。
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| {
                let svc = service_name.to_string();
                async move {
                    let id = client.client_id().to_string();
                    let name = client.client_name().to_string();
                    let res =
                        tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc))
                            .await;
                    let outcome = match res {
                        Ok(Ok(instances)) => Ok(instances),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow::anyhow!("拉取超时({:?})", INSTANCE_FETCH_TIMEOUT)),
                    };
                    (id, name, outcome)
                }
            })
            .collect();
        let results = futures::future::join_all(futures).await;

        let mut all_instances = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut errors = Vec::new();
        let mut success_count = 0;

        for (id, name, outcome) in results {
            match outcome {
                Ok(instances) => {
                    success_count += 1;
                    for inst in instances {
                        if seen_ids.insert(inst.instance_id.clone()) {
                            all_instances.push(inst);
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务 [service={}] 实例失败: {:?}",
                        id,
                        service_name,
                        e
                    );
                    errors.push(format!("{}: {:?}", name, e));
                }
            }
        }

        if success_count == 0 {
            return Err(anyhow::anyhow!(
                "复合服务发现客户端获取服务实例全部失败: {}",
                errors.join("; ")
            ));
        }

        Ok(all_instances)
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let clients = self.clients.load_full();
        let mut all_services = HashSet::new();
        for client in clients.iter() {
            match client.get_services().await {
                Ok(services) => {
                    all_services.extend(services);
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务列表失败: {:?}",
                        client.client_id(),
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
        let clients = self.clients.load_full();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for client in clients.iter() {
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
        use parking_lot::Mutex;
        use tokio::time::timeout;

        let clients = self.clients.load_full();
        let clients_len = clients.len();
        let cache = Arc::new(Mutex::new(vec![Vec::new(); clients_len]));

        // 1. 并发并行拉取所有子客户端的初始实例列表，并增加 1 秒超时防阻塞保护
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| {
                let svc = service_name.to_string();
                async move {
                    match timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc)).await {
                        Ok(Ok(insts)) => insts,
                        _ => vec![],
                    }
                }
            })
            .collect();

        let initial_lists = join_all(futures).await;

        // 2. 极速写入同步 cache
        {
            let mut guard = cache.lock();
            for (idx, list) in initial_lists.into_iter().enumerate() {
                guard[idx] = list;
            }
        }

        // 合并所有子客户端 cache 并去重(与推送回调共用,保证行为一致)。
        let merge_cache = |guard: &Mutex<Vec<Vec<ServiceInstance>>>| -> Vec<ServiceInstance> {
            let guard = guard.lock();
            let mut merged_instances = Vec::new();
            let mut merged_seen_ids = HashSet::new();
            for list in guard.iter() {
                for inst in list {
                    if merged_seen_ids.insert(inst.instance_id.clone()) {
                        merged_instances.push(inst.clone());
                    }
                }
            }
            merged_instances
        };

        // 3. 循环注册订阅变动通知
        for (idx, client) in clients.iter().enumerate() {
            let cache_clone = cache.clone();
            let callback_clone = callback.clone();

            let sub_callback = Arc::new(move |new_insts: Vec<ServiceInstance>| {
                // 使用 parking_lot 同步锁，无任何 async 挂起及内存分配开销，0 协程调度延迟
                cache_clone.lock()[idx] = new_insts;
                // 在当前执行线程内直接触发回调更新负载均衡器缓存
                callback_clone(merge_cache(&cache_clone));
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

        // 4. 下发初始合并快照:子源(尤其 Static)subscribe 后不会主动回推当前状态,
        //    若不主动下发,「初始拉取 → 订阅注册」窗口期内的实例变更将永久丢失。
        callback(merge_cache(&cache));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceInstance;

    struct MockDiscoveryClient {
        id: String,
        name: String,
        instances: Result<Vec<ServiceInstance>>,
    }

    impl MockDiscoveryClient {
        fn new_arc(
            id: &str,
            name: &str,
            instances: Vec<ServiceInstance>,
        ) -> Arc<dyn DiscoveryClient> {
            Arc::new(Self {
                id: id.to_string(),
                name: name.to_string(),
                instances: Ok(instances),
            })
        }
    }

    #[async_trait]
    impl DiscoveryClient for MockDiscoveryClient {
        fn client_name(&self) -> &str {
            &self.name
        }

        fn client_id(&self) -> &str {
            &self.id
        }

        async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
            match &self.instances {
                Ok(insts) => Ok(insts.clone()),
                Err(e) => Err(anyhow::anyhow!("{}", e)),
            }
        }

        async fn get_services(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            _callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
        ) -> Result<()> {
            Ok(())
        }
    }

    fn inst(id: &str, svc: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: svc.to_string(),
            ip: "127.0.0.1".to_string(),
            port,
            weight: 100,
            metadata: std::collections::HashMap::new(),
            active_conns: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    #[tokio::test]
    async fn test_composite_discovery_all_success() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let client2 = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("2", "test", 8081)]);

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 2);
    }

    #[tokio::test]
    async fn test_composite_discovery_partial_failure() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let client2 = Arc::new(MockDiscoveryClient {
            id: "n1".to_string(),
            name: "Nacos".to_string(),
            instances: Err(anyhow::anyhow!("Nacos connection failed")),
        }) as Arc<dyn DiscoveryClient>;

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].instance_id, "1");
    }

    #[tokio::test]
    async fn test_composite_discovery_all_failure() {
        let client1 = Arc::new(MockDiscoveryClient {
            id: "s1".to_string(),
            name: "Static".to_string(),
            instances: Err(anyhow::anyhow!("Static config error")),
        }) as Arc<dyn DiscoveryClient>;
        let client2 = Arc::new(MockDiscoveryClient {
            id: "n1".to_string(),
            name: "Nacos".to_string(),
            instances: Err(anyhow::anyhow!("Nacos timeout")),
        }) as Arc<dyn DiscoveryClient>;

        let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
        let res = composite.get_instances("test").await;
        assert!(res.is_err());
        let err_msg = format!("{:?}", res.err().unwrap());
        assert!(err_msg.contains("Static config error"));
        assert!(err_msg.contains("Nacos timeout"));
    }

    #[tokio::test]
    async fn test_composite_add_remove_client() {
        let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
        let composite = CompositeDiscoveryClient::new(vec![client1]);
        assert_eq!(composite.client_ids(), vec!["s1".to_string()]);

        // 新增 s2
        let client2 = MockDiscoveryClient::new_arc("s2", "Static", vec![inst("2", "test", 8081)]);
        composite.add_client(client2);
        assert_eq!(
            composite.client_ids(),
            vec!["s1".to_string(), "s2".to_string()]
        );
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 2);

        // 同 id 视为更新:s2 内容替换
        let client2_update =
            MockDiscoveryClient::new_arc("s2", "Static", vec![inst("3", "test", 8082)]);
        composite.add_client(client2_update);
        assert_eq!(
            composite.client_ids(),
            vec!["s1".to_string(), "s2".to_string()]
        );
        let res = composite.get_instances("test").await.unwrap();
        assert!(res.iter().any(|i| i.instance_id == "3"));
        assert!(!res.iter().any(|i| i.instance_id == "2"));

        // 移除 s1
        assert!(composite.remove_client("s1").await);
        assert_eq!(composite.client_ids(), vec!["s2".to_string()]);
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].instance_id, "3");

        // 移除不存在的 id
        assert!(!composite.remove_client("nope").await);
    }
}
