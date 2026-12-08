use crate::ServiceInstance;
use crate::client::{DiscoveryClient, SubscriptionToken};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::task::JoinHandle;

type DiscoveryCallback = Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>;
type SubscriberList = Vec<(SubscriptionToken, DiscoveryCallback)>;

/// DNS 域名服务发现客户端。
///
/// `service_name` 是路由 `lb://` 引用的服务名,`domain` 是 DNS 解析目标,二者解耦。
/// 构造时解析域名获取初始 IP 列表,后台周期性重新解析;
/// IP 集合变化时通知订阅者刷新负载均衡器缓存。
pub struct DnsDiscoveryClient {
    /// 源唯一标识,对应 DiscoveryConfig 的 id
    id: String,
    /// 服务名,路由用 `lb://<service_name>` 引用此源
    service_name: String,
    /// DNS 解析目标域名
    domain: String,
    /// 共享实例缓存:后台任务写,get_instances 读
    instances: Arc<ArcSwap<Vec<ServiceInstance>>>,
    /// 共享订阅者列表:后台任务通知变更时读,subscribe/unsubscribe 写
    subscribers: Arc<Mutex<HashMap<String, SubscriberList>>>,
    /// 后台解析任务句柄:dispose 或 Drop 时 abort
    task_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for DnsDiscoveryClient {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.lock().take() {
            handle.abort();
        }
    }
}

impl DnsDiscoveryClient {
    /// 创建 DNS 发现客户端,执行初始解析并启动后台周期解析任务。
    ///
    /// `port` 为 None 时实例端口设为 0(哨兵值),由 `select_lb_peer` 按路由
    /// TLS 设置解析为 80/443。`resolve_interval_secs` 为 0 时仅做初始解析,
    /// 不启动后台任务。初始解析失败不返回 Err(域名可能暂时不可达),后台任务会持续重试。
    pub async fn new(
        id: String,
        service_name: String,
        domain: String,
        port: Option<u16>,
        resolve_interval_secs: u64,
        ip_version: String,
    ) -> Self {
        let instances = Arc::new(ArcSwap::from_pointee(Vec::new()));
        let subscribers = Arc::new(Mutex::new(HashMap::new()));

        // 初始解析(port None 时 resolve_domain 内部用 0 做 lookup 端口)
        // 解析结果按成败记录:初始解析失败(resolve_interval_secs=0 时)触发
        // 一次性后台重试;解析成功但无记录(域名无 A 记录)是合法空结果,
        // 不视为失败——旧实现用「实例列表为空」判定,把空结果误当失败,
        // 启动无谓的一次性后台任务(多解析一次即退出,行为无害但语义不符)。
        let mut initial_failed = false;
        match Self::resolve_domain(&domain, &service_name, port, &ip_version).await {
            Ok(insts) => {
                log::info!(
                    "DNS 源 [id={}, service={}, domain={}] 初始解析成功,{} 个实例",
                    id,
                    service_name,
                    domain,
                    insts.len()
                );
                instances.store(Arc::new(insts));
            }
            Err(e) => {
                initial_failed = true;
                log::warn!(
                    "DNS 源 [id={}, service={}, domain={}] 初始解析失败:{:?},后台任务将持续重试",
                    id,
                    service_name,
                    domain,
                    e
                );
            }
        }

        // 启动后台周期解析任务。
        // resolve_interval_secs=0 时:仅在初始解析失败的情况下启动一次性重试任务,
        // 避免域名暂时不可达导致实例永久为空;初始解析成功(含成功但无记录)
        // 则不启动任何后台任务。
        let need_background = resolve_interval_secs > 0 || initial_failed;
        let task_handle = if need_background {
            let task_instances = instances.clone();
            let task_subscribers = subscribers.clone();
            let task_domain = domain.clone();
            let task_service = service_name.clone();
            let task_id = id.clone();
            let task_ip_version = ip_version.clone();
            Some(tokio::spawn(async move {
                // resolve_interval_secs=0 时为一次性重试模式(初始解析失败触发):
                // 解析成功即退出;失败则按固定间隔重试,成功后退出。
                // resolve_interval_secs>0 时为周期解析模式:永不退出。
                let interval = Duration::from_secs(if resolve_interval_secs > 0 {
                    resolve_interval_secs
                } else {
                    10 // 一次性重试模式的固定间隔
                });
                let one_shot = resolve_interval_secs == 0;
                let mut retry_count = 0;
                const MAX_ONE_SHOT_RETRIES: usize = 5;
                loop {
                    tokio::time::sleep(interval).await;
                    match Self::resolve_domain(&task_domain, &task_service, port, &task_ip_version)
                        .await
                    {
                        Ok(new_insts) => {
                            let old_insts = task_instances.load_full();
                            // IP 集合变化才通知:按 instance_id 比对,
                            // 避免仅顺序变化也触发整表刷新。
                            let old_ids: HashSet<&str> =
                                old_insts.iter().map(|i| i.instance_id.as_str()).collect();
                            let new_ids: HashSet<&str> =
                                new_insts.iter().map(|i| i.instance_id.as_str()).collect();
                            if old_ids != new_ids {
                                log::info!(
                                    "DNS 源 [id={}, service={}, domain={}] 解析结果变更:{} -> {} 个实例",
                                    task_id,
                                    task_service,
                                    task_domain,
                                    old_insts.len(),
                                    new_insts.len()
                                );
                                task_instances.store(Arc::new(new_insts.clone()));
                                // 通知所有订阅者:先克隆回调列表再释放锁,避免持锁调用回调
                                let callbacks: Vec<DiscoveryCallback> = {
                                    let subs = task_subscribers.lock();
                                    subs.values()
                                        .flatten()
                                        .map(|(_, cb): &(SubscriptionToken, DiscoveryCallback)| {
                                            cb.clone()
                                        })
                                        .collect()
                                };
                                for cb in &callbacks {
                                    cb(new_insts.clone());
                                }
                            }
                            if one_shot {
                                return; // 一次性重试成功,退出
                            }
                        }
                        Err(e) => {
                            log::warn!(
                                "DNS 源 [id={}, service={}, domain={}] 解析失败:{:?}",
                                task_id,
                                task_service,
                                task_domain,
                                e
                            );
                            if one_shot {
                                retry_count += 1;
                                if retry_count >= MAX_ONE_SHOT_RETRIES {
                                    log::error!(
                                        "DNS 源 [id={}, service={}, domain={}] 一次性初始重试已达上限 ({} 次)，停止后台重试任务",
                                        task_id,
                                        task_service,
                                        task_domain,
                                        MAX_ONE_SHOT_RETRIES
                                    );
                                    return;
                                }
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        Self {
            id,
            service_name,
            domain,
            instances,
            subscribers,
            task_handle: Mutex::new(task_handle),
        }
    }

    /// 解析域名为 ServiceInstance 列表。
    ///
    /// 使用系统 DNS 解析器(tokio::net::lookup_host),5s 超时防无限阻塞。
    /// 多 A 记录每个 IP 生成一个实例,IP 去重。
    /// `ip_version` 过滤:"ipv4" 仅保留 IPv4,"ipv6" 仅保留 IPv6,"both" 全部保留。
    /// `port` 为 None 时实例端口设为 0(哨兵值),由 `select_lb_peer` 按路由
    /// TLS 设置解析为 80/443;DNS lookup 本身用 0 端口(仅做 A 记录查询)。
    /// instance_id 格式 `ip#port#service_name`,与 Static/Nacos 对齐,确保多源同实例可去重。
    async fn resolve_domain(
        domain: &str,
        service_name: &str,
        port: Option<u16>,
        ip_version: &str,
    ) -> Result<Vec<ServiceInstance>> {
        // DNS lookup 需要端口参数,但 A 记录查询不依赖端口;用 0 即可
        let lookup_port = port.unwrap_or(0);
        let lookup = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((domain, lookup_port)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("DNS 解析超时(5s)"))?
        .map_err(|e| anyhow::anyhow!("DNS 解析失败:{:?}", e))?;

        let want_v4 = ip_version != "ipv6";
        let want_v6 = ip_version != "ipv4";

        let mut seen = HashSet::new();
        let mut instances = Vec::new();
        for addr in lookup {
            // IP 版本过滤
            let is_v4 = addr.is_ipv4();
            if is_v4 && !want_v4 {
                continue;
            }
            if !is_v4 && !want_v6 {
                continue;
            }
            let ip = addr.ip().to_string();
            // DNS 可能返回重复 IP,去重
            if !seen.insert(ip.clone()) {
                continue;
            }
            instances.push(ServiceInstance {
                instance_id: format!("{}#{}#{}", ip, lookup_port, service_name),
                service_name: service_name.to_string(),
                ip,
                port: lookup_port,
                // 存储 domain 供 proxy 层重写 Host 头和 SNI:
                // DNS 发现源的 domain 与 service_name 解耦,转发时需要用域名而非服务名
                metadata: HashMap::from([("_dns_domain".to_string(), domain.to_string())]),
                weight: 100,
                active_conns: Arc::new(AtomicUsize::new(0)),
            });
        }

        // 解析成功但无记录(服务下线/Nacos 化迁移)时返回空列表而非 Err:
        // 空结果是合法状态,周期模式下必须传播给订阅者,把已删除的实例从
        // LB 池中移除;若在此返回 Err,后台任务保留旧实例列表并仅打 warn,
        // 网关会无限期把流量打向已删除的 IP。真正的解析失败(超时/NXDOMAIN
        // 等 lookup_host 错误)仍走 Err,后台任务保留旧列表继续重试。
        Ok(instances)
    }
}

#[async_trait]
impl DiscoveryClient for DnsDiscoveryClient {
    fn client_name(&self) -> &str {
        "Dns"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    /// 优雅释放:终止后台 DNS 解析任务。
    async fn dispose(&self) -> Result<()> {
        let handle = self.task_handle.lock().take();
        if let Some(h) = handle {
            h.abort();
            log::info!(
                "DNS 源 [id={}, service={}, domain={}] 后台解析任务已终止",
                self.id,
                self.service_name,
                self.domain
            );
        }
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        // 仅匹配本源的服务名,其他服务名返回空(与 Static 未知服务返回空一致)
        if service_name == self.service_name {
            Ok(self.instances.load_full().as_ref().clone())
        } else {
            Ok(vec![])
        }
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![self.service_name.clone()])
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<SubscriptionToken> {
        // 本源只服务一个 service_name(DNS 域名与服务名一一对应,get_instances/
        // get_services 均按此守卫):其他服务名的订阅必须拒绝,否则后台任务
        // 通知路径会把这些订阅者的回调也广播上本域名的实例(跨服务实例污染,
        // 见后台任务的通知收集逻辑)——composite 对每个子客户端都注册每个
        // 被引用服务的订阅,不设防会把「order」的订阅注册到「my-api」的
        // DNS 源上,域名 IP 变更时 order 的 LB 池混入 my-api 的实例。
        if service_name != self.service_name {
            return Err(anyhow::anyhow!(
                "DNS 源 [id={}] 仅服务 [service={}],拒绝服务名 [{}] 的订阅",
                self.id,
                self.service_name,
                service_name
            ));
        }
        let token = SubscriptionToken::new();
        let mut subs = self.subscribers.lock();
        subs.entry(service_name.to_string())
            .or_default()
            .push((token, callback));
        Ok(token)
    }

    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let mut subs = self.subscribers.lock();
        if let Some(list) = subs.get_mut(service_name) {
            list.retain(|(t, _)| t != token);
            if list.is_empty() {
                subs.remove(service_name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    #[tokio::test]
    async fn client_name_and_id() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "nonexistent.invalid".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        assert_eq!(client.client_name(), "Dns");
        assert_eq!(client.client_id(), "d1");
    }

    #[tokio::test]
    async fn get_instances_returns_empty_for_nonexistent_domain() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "nonexistent.invalid".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let insts = client.get_instances("my-api").await.unwrap();
        assert!(insts.is_empty(), "不可达域名应返回空实例列表");
    }

    #[tokio::test]
    async fn get_instances_returns_empty_for_wrong_service_name() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let insts = client.get_instances("wrong-service").await.unwrap();
        assert!(insts.is_empty(), "不匹配的服务名应返回空");
    }

    #[tokio::test]
    async fn get_instances_returns_resolved_for_localhost() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let insts = client.get_instances("my-api").await.unwrap();
        assert!(!insts.is_empty(), "localhost 应解析到至少一个 IP");
        // 验证实例字段:service_name 为配置的服务名,而非域名
        for i in &insts {
            assert_eq!(i.port, 8080);
            assert_eq!(i.service_name, "my-api");
            assert!(i.instance_id.contains("#8080#my-api"));
        }
    }

    #[tokio::test]
    async fn get_instances_port_none_sets_zero() {
        // port 为 None 时实例端口应为 0(哨兵值),由 select_lb_peer 解析为 80/443
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            None,
            0,
            "ipv4".to_string(),
        )
        .await;
        let insts = client.get_instances("my-api").await.unwrap();
        assert!(!insts.is_empty());
        for i in &insts {
            assert_eq!(i.port, 0, "port None 时实例端口应为 0(哨兵值)");
        }
    }

    #[tokio::test]
    async fn get_services_returns_service_name() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let svcs = client.get_services().await.unwrap();
        assert_eq!(svcs, vec!["my-api".to_string()]);
    }

    #[tokio::test]
    async fn subscribe_rejects_foreign_service_name() {
        // 回归:跨服务实例污染——本源只服务自身 service_name,composite 对每个
        // 子客户端注册每个被引用服务的订阅;不设防时「order」的订阅会登记在
        // 「my-api」的 DNS 源上,域名 IP 变更会把 my-api 实例广播给 order 的 LB。
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let err = client
            .subscribe("order", Arc::new(|_| {}))
            .await
            .expect_err("非本源服务的订阅必须拒绝");
        assert!(
            format!("{err}").contains("my-api"),
            "错误应指明本源服务名,实际: {err}"
        );
    }

    #[tokio::test]
    async fn subscribe_and_unsubscribe() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            0,
            "ipv4".to_string(),
        )
        .await;
        let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
        let received_clone = received.clone();
        let token = client
            .subscribe(
                "my-api",
                Arc::new(move |insts| {
                    received_clone.lock().push(insts);
                }),
            )
            .await
            .unwrap();

        client.unsubscribe("my-api", &token).await.unwrap();
        // 幂等:重复 unsubscribe 不报错
        client.unsubscribe("my-api", &token).await.unwrap();
    }

    #[tokio::test]
    async fn dispose_aborts_background_task() {
        let client = DnsDiscoveryClient::new(
            "d1".to_string(),
            "my-api".to_string(),
            "localhost".to_string(),
            Some(8080),
            1,
            "ipv4".to_string(),
        )
        .await;
        client.dispose().await.unwrap();
        // 再次 dispose 幂等
        client.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn resolve_domain_deduplicates_ips() {
        let insts = DnsDiscoveryClient::resolve_domain("localhost", "my-api", Some(8080), "ipv4")
            .await
            .unwrap();
        let ips: Vec<&str> = insts.iter().map(|i| i.ip.as_str()).collect();
        let unique_ips: HashSet<&str> = ips.iter().copied().collect();
        assert_eq!(ips.len(), unique_ips.len(), "IP 不应有重复");
    }
}
