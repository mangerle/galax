use crate::ServiceInstance;
use crate::client::DiscoveryClient;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    /// 已建立订阅的服务:service_name -> 订阅上下文(子源 cache + 合并回调)。
    /// 源替换/移除时据此维护 cache 并重放订阅,保证已懒加载的 LB 持续收到实例变更。
    subscriptions: Mutex<HashMap<String, Arc<ServiceSubscription>>>,
}

/// 单服务的订阅上下文:各子源最新实例 cache + 合并回调。
struct ServiceSubscription {
    /// client_id -> 最新实例列表
    cache: Mutex<BTreeMap<String, Vec<ServiceInstance>>>,
    /// 合并回调(LB 实例刷新)
    callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
}

impl ServiceSubscription {
    /// 合并所有子源实例并去重。
    ///
    /// cache 用 BTreeMap 按 client_id 有序遍历:多源提供相同 instance_id 时,
    /// 胜者确定(id 字典序最小者),不再随 HashMap 迭代序/重哈希在两次推送间翻转。
    fn merge_cache(&self) -> Vec<ServiceInstance> {
        let guard = self.cache.lock();
        let mut merged_instances = Vec::new();
        let mut merged_seen_ids = HashSet::new();
        for list in guard.values() {
            for inst in list {
                if merged_seen_ids.insert(inst.instance_id.clone()) {
                    merged_instances.push(inst.clone());
                }
            }
        }
        merged_instances
    }
}

impl CompositeDiscoveryClient {
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self {
            clients: ArcSwap::new(Arc::new(clients)),
            subscriptions: Mutex::new(HashMap::new()),
        }
    }

    /// 运行期新增子客户端;若 id 已存在则视为更新(先移除旧的再压入新的)。
    ///
    /// 替换时对旧客户端执行 [`DiscoveryClient::dispose`](注销订阅/断连),
    /// 并**为新客户端重放所有已订阅服务的变更推送**——否则旧订阅随 dispose 消失后,
    /// 已懒加载的 LB 收不到实例变更(仅剩首次拉取快照),直到策略变更驱逐 LB 才会恢复。
    pub async fn add_client(&self, client: Arc<dyn DiscoveryClient>) {
        let replaced = {
            let current = self.clients.load_full();
            current
                .iter()
                .find(|c| c.client_id() == client.client_id())
                .cloned()
        };
        self.clients.rcu(|existing| {
            let mut next: Vec<Arc<dyn DiscoveryClient>> = (**existing).clone();
            next.retain(|c| c.client_id() != client.client_id());
            next.push(client.clone());
            Arc::new(next)
        });

        if let Some(old) = replaced {
            // 优雅释放旧客户端(注销订阅/断连),防止订阅与连接随更新循环累积泄漏
            if let Err(e) = old.dispose().await {
                log::warn!(
                    "服务发现客户端 [id={}] 销毁失败: {:?}",
                    client.client_id(),
                    e
                );
            }
            // 为新客户端重放已订阅服务的推送
            let subscriptions: Vec<(String, Arc<ServiceSubscription>)> = self
                .subscriptions
                .lock()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (svc, sub) in subscriptions {
                Self::register_one_source(&client, &svc, &sub).await;
                // 新源实例并入后下发一次合并快照
                (sub.callback)(sub.merge_cache());
            }
        }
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

        // 3. 清理该源在订阅 cache 中的条目并触发合并:
        //    已删除源的实例必须即时从合并结果中消失,而不是残留在 cache 直到下次推送。
        for sub in self.subscriptions.lock().values() {
            if sub.cache.lock().remove(id).is_some() {
                (sub.callback)(sub.merge_cache());
            }
        }

        // 4. 优雅释放(断连/注销订阅)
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

    /// 为单个子源建立订阅:拉取初始实例写入订阅 cache(1s 超时防阻塞),
    /// 并注册变更回调。add_client 源替换重放时使用(单源,无需并行)。
    async fn register_one_source(
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) {
        use tokio::time::timeout;

        let initial =
            match timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(service_name)).await {
                Ok(Ok(insts)) => insts,
                _ => vec![],
            };
        let client_id = client.client_id().to_string();
        sub.cache.lock().insert(client_id, initial);

        // 重放路径单源失败只告警,不阻断其他源(与 subscribe 的「全部失败才整体失败」不同)
        if let Err(e) = Self::register_callback(client, service_name, sub).await {
            log::warn!("{}", e);
        }
    }

    /// 为单个子源注册变更回调(写 cache 后合并触发上层回调)。初始实例由调用方预填。
    /// 返回 Err 表示该子源订阅注册失败,由调用方负责告警与失败统计。
    async fn register_callback(
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) -> Result<()> {
        // 使用 parking_lot 同步锁，无任何 async 挂起及内存分配开销，0 协程调度延迟
        let sub_clone = sub.clone();
        let cid = client.client_id().to_string();
        let sub_callback = Arc::new(move |new_insts: Vec<ServiceInstance>| {
            sub_clone.cache.lock().insert(cid.clone(), new_insts);
            // 在当前执行线程内直接触发回调更新负载均衡器缓存
            (sub_clone.callback)(sub_clone.merge_cache());
        });

        client
            .subscribe(service_name, sub_callback)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                )
            })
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
        let subscription = Arc::new(ServiceSubscription {
            cache: Mutex::new(BTreeMap::new()),
            callback,
        });
        // 允许重复订阅:LB 策略变更驱逐后重建会再次 subscribe 同一服务。
        // 旧订阅替换为新订阅(旧的 sub_callback 仍被子客户端持有,其回调写入已被
        // 替换的旧 cache,仅无效工作,无泄漏)。
        self.subscriptions
            .lock()
            .insert(service_name.to_string(), subscription.clone());

        // 1. 并发拉取所有子源初始实例(单源 1s 超时):串行拉取会使多源懒加载
        //    首请求延迟退化为 N×1s。统计各源拉取成败,供末尾的失败判定使用。
        let clients = self.clients.load_full();
        let mut failed_fetch: Vec<String> = Vec::new();
        {
            use futures::future::join_all;
            use tokio::time::timeout;
            let futures: Vec<_> = clients
                .iter()
                .cloned()
                .map(|client| {
                    let svc = service_name.to_string();
                    async move {
                        let id = client.client_id().to_string();
                        let name = client.client_name().to_string();
                        let res = timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc)).await;
                        let (insts, ok) = match res {
                            Ok(Ok(i)) => (i, true),
                            _ => (vec![], false),
                        };
                        (id, name, insts, ok)
                    }
                })
                .collect();
            for (id, name, insts, ok) in join_all(futures).await {
                if !ok {
                    failed_fetch.push(name);
                }
                subscription.cache.lock().insert(id, insts);
            }
        }

        // 2. 逐个注册变更回调(SDK 注册调用,串行),统计订阅注册成败。
        let mut failed_subscribe: Vec<String> = Vec::new();
        for client in clients.iter() {
            if let Err(e) = Self::register_callback(client, service_name, &subscription).await {
                log::warn!(
                    "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
                failed_subscribe.push(client.client_name().to_string());
            }
        }

        // 3. 失败判定:初始拉取与订阅注册对**全部**子源都失败时,本次订阅整体失败。
        //    此时返回 Err 让 LB 层不缓存空实例列表(OnceCell 保持未初始化,下个请求
        //    重试),否则「首请求空实例 → 缓存进 OnceCell → 恢复后无变更事件」会
        //    造成该服务永久 503。部分成功(任一源拉取或订阅成功)保持原行为不变。
        if !clients.is_empty()
            && failed_fetch.len() == clients.len()
            && failed_subscribe.len() == clients.len()
        {
            // 撤下刚插入的订阅:全部子源均未注册成功,不残留空转条目
            self.subscriptions.lock().remove(service_name);
            return Err(anyhow::anyhow!(
                "复合服务发现客户端订阅服务 [{}] 失败:全部 {} 个子源初始拉取与订阅注册均失败(拉取失败源: {},订阅失败源: {})",
                service_name,
                clients.len(),
                failed_fetch.join(", "),
                failed_subscribe.join(", ")
            ));
        }

        // 4. 下发初始合并快照:子源(尤其 Static)subscribe 后不会主动回推当前状态,
        //    若不主动下发,「初始拉取 → 订阅注册」窗口期内的实例变更将永久丢失。
        (subscription.callback)(subscription.merge_cache());

        Ok(())
    }

    /// 取消指定服务的订阅:转发所有子客户端注销 + 移除订阅注册表。
    /// 由 LB 策略驱逐重建时调用,防止旧回调(持有被驱逐 LB 的 Arc)被保活泄漏。
    async fn unsubscribe(&self, service_name: &str) -> Result<()> {
        self.subscriptions.lock().remove(service_name);
        let clients = self.clients.load_full();
        for client in clients.iter() {
            if let Err(e) = client.unsubscribe(service_name).await {
                log::warn!(
                    "子服务发现客户端 {} 取消订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
            }
        }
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
        composite.add_client(client2).await;
        assert_eq!(
            composite.client_ids(),
            vec!["s1".to_string(), "s2".to_string()]
        );
        let res = composite.get_instances("test").await.unwrap();
        assert_eq!(res.len(), 2);

        // 同 id 视为更新:s2 内容替换
        let client2_update =
            MockDiscoveryClient::new_arc("s2", "Static", vec![inst("3", "test", 8082)]);
        composite.add_client(client2_update).await;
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
