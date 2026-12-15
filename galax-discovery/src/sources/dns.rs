use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use galax_model::IpVersion;
use tokio::sync::watch;

use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::{
    PullBackend, PullOutcome, ServiceNamePolicy, ServiceScope, SourceCore, SourceIngest, SourceSpec,
};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};

/// DNS 域名服务发现客户端。
///
/// `service_name` 是路由 `lb://` 引用的服务名，`domain` 是 DNS 解析目标，二者解耦。
/// 首次解析与周期刷新由 [`SourceCore`] 统一驱动，本类型只保留 DNS 解析与
/// 原始实例映射。
pub struct DnsDiscoveryClient {
    pub(crate) core: Arc<SourceCore>,
}

/// `DnsDiscoveryClient` 构造参数。
pub struct DnsDiscoveryParams {
    pub id: String,
    pub service_name: String,
    pub domain: String,
    pub port: Option<u16>,
    pub resolve_interval_secs: u64,
    pub ip_version: IpVersion,
}

impl DnsDiscoveryClient {
    /// 创建 DNS 发现客户端，执行初始解析并按需启动后台周期解析。
    ///
    /// `port` 为 None 时实例端口设为 0（哨兵值），由 `select_lb_peer` 按路由
    /// TLS 设置解析为 80/443。`resolve_interval_secs` 为 0 时仅做初始解析，
    /// 不启动后台任务；初始解析失败不会返回错误，首次订阅时会再尝试一次。
    pub async fn new(params: DnsDiscoveryParams) -> Self {
        let DnsDiscoveryParams {
            id,
            service_name,
            domain,
            port,
            resolve_interval_secs,
            ip_version,
        } = params;
        let backend = Arc::new(DnsPullBackend {
            service_name: service_name.clone(),
            domain,
            port,
            ip_version,
        });
        let interval =
            (resolve_interval_secs > 0).then(|| Duration::from_secs(resolve_interval_secs));
        let core = SourceCore::new(SourceSpec {
            id,
            name: "Dns",
            scope: ServiceScope::Single(service_name),
            normalizer: ServiceNamePolicy::Identity,
            ingest: SourceIngest::Pull { backend, interval },
        });
        core.start().await;
        Self { core }
    }

    /// 解析域名为 `ServiceInstance` 列表。
    ///
    /// 使用系统 DNS 解析器（`tokio::net::lookup_host`），5 秒超时防无限阻塞。
    /// 多 A 记录每个 IP 生成一个实例，IP 去重。
    /// `ip_version` 过滤：`Ipv4` 仅保留 IPv4，`Ipv6` 仅保留 IPv6，`Both` 全部保留。
    /// `port` 为 None 时实例端口设为 0（哨兵值），DNS lookup 本身用 0 端口。
    /// instance_id 格式 `ip#port#service_name`，与 Static/Nacos 对齐，确保多源同实例可去重。
    async fn resolve_domain(
        domain: &str,
        service_name: &str,
        port: Option<u16>,
        ip_version: IpVersion,
    ) -> DiscoveryResult<Vec<ServiceInstance>> {
        let lookup_port = port.unwrap_or(0);
        let lookup = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((domain, lookup_port)),
        )
        .await
        .map_err(|_| DiscoveryError::OperationFailed {
            source_id: service_name.to_string(),
            operation: "DNS 解析".to_string(),
            details: format!("域名 {domain} 解析超时(5s)"),
        })?
        .map_err(|error| DiscoveryError::OperationFailed {
            source_id: service_name.to_string(),
            operation: "DNS 解析".to_string(),
            details: format!("域名 {domain} 解析失败: {error:?}"),
        })?;

        let want_v4 = ip_version != IpVersion::Ipv6;
        let want_v6 = ip_version != IpVersion::Ipv4;

        let mut seen = HashSet::new();
        let mut instances = Vec::new();
        for addr in lookup {
            let is_v4 = addr.is_ipv4();
            if is_v4 && !want_v4 {
                continue;
            }
            if !is_v4 && !want_v6 {
                continue;
            }
            let ip = addr.ip().to_string();
            if !seen.insert(ip.clone()) {
                continue;
            }
            instances.push(ServiceInstance {
                instance_id: ServiceInstance::default_instance_id(&ip, lookup_port, service_name),
                service_name: service_name.to_string(),
                ip,
                port: lookup_port,
                metadata: HashMap::new(),
                weight: 100,
                // 存储 domain 供 proxy 层与健康检查重写 Host 头和 SNI：
                // DNS 发现源的 domain 与 service_name 解耦，转发时需要用域名而非服务名。
                sni_host: Some(domain.to_string()),
            });
        }

        // 解析成功但无记录是合法空结果，必须传播给订阅者以移除已下线的实例；
        // 真正的解析失败（超时/NXDOMAIN）仍走 Err，由内核保留旧快照并重试。
        Ok(instances)
    }
}

/// DNS 拉取后端：一次解析对应单服务实例表。
struct DnsPullBackend {
    service_name: String,
    domain: String,
    port: Option<u16>,
    ip_version: IpVersion,
}

#[async_trait]
impl PullBackend for DnsPullBackend {
    async fn pull(&self) -> DiscoveryResult<PullOutcome> {
        let instances = DnsDiscoveryClient::resolve_domain(
            &self.domain,
            &self.service_name,
            self.port,
            self.ip_version,
        )
        .await?;
        let mut map = HashMap::with_capacity(1);
        map.insert(self.service_name.clone(), instances);
        Ok(PullOutcome::Updated(map))
    }
}

#[async_trait]
impl DiscoveryQuery for DnsDiscoveryClient {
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
impl DiscoveryClient for DnsDiscoveryClient {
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

    fn test_params(domain: &str, port: Option<u16>, interval: u64) -> DnsDiscoveryParams {
        DnsDiscoveryParams {
            id: "d1".to_string(),
            service_name: "my-api".to_string(),
            domain: domain.to_string(),
            port,
            resolve_interval_secs: interval,
            ip_version: IpVersion::Ipv4,
        }
    }

    #[tokio::test]
    async fn client_name_and_id() {
        let client =
            DnsDiscoveryClient::new(test_params("nonexistent.invalid", Some(8080), 0)).await;
        assert_eq!(client.client_name(), "Dns");
        assert_eq!(client.client_id(), "d1");
    }

    #[tokio::test]
    async fn get_instances_returns_empty_for_nonexistent_domain() {
        let client =
            DnsDiscoveryClient::new(test_params("nonexistent.invalid", Some(8080), 0)).await;
        let instances = client.get_instances("my-api").await.unwrap();
        assert!(instances.is_empty(), "不可达域名应返回空实例列表");
    }

    #[tokio::test]
    async fn get_instances_returns_empty_for_wrong_service_name() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 0)).await;
        let instances = client.get_instances("wrong-service").await.unwrap();
        assert!(instances.is_empty(), "不匹配的服务名应返回空");
    }

    #[tokio::test]
    async fn get_instances_returns_resolved_for_localhost() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 0)).await;
        let instances = client.get_instances("my-api").await.unwrap();
        assert!(!instances.is_empty(), "localhost 应解析到至少一个 IP");
        for instance in &instances {
            assert_eq!(instance.port, 8080);
            assert_eq!(instance.service_name, "my-api");
            assert!(instance.instance_id.contains("#8080#my-api"));
        }
    }

    #[tokio::test]
    async fn get_instances_port_none_sets_zero() {
        let client = DnsDiscoveryClient::new(test_params("localhost", None, 0)).await;
        let instances = client.get_instances("my-api").await.unwrap();
        assert!(!instances.is_empty());
        for instance in &instances {
            assert_eq!(instance.port, 0, "port None 时实例端口应为 0(哨兵值)");
        }
    }

    #[tokio::test]
    async fn get_services_returns_service_name() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 0)).await;
        let services = client.get_services().await.unwrap();
        assert_eq!(services, vec!["my-api".to_string()]);
    }

    #[tokio::test]
    async fn watch_service_rejects_foreign_service_name() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 0)).await;
        let error = client
            .watch_service("order")
            .await
            .expect_err("非本源服务的订阅必须拒绝");
        assert!(
            format!("{error}").contains("my-api"),
            "错误应指明本源服务名,实际: {error}"
        );
    }

    #[tokio::test]
    async fn watch_service_returns_initial_snapshot() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 0)).await;
        let rx = client.watch_service("my-api").await.unwrap();
        assert!(!rx.borrow().is_empty());
        drop(rx);
        client.unwatch_service("my-api").await.unwrap();
        assert!(client.core.hub.active_services().is_empty());
    }

    #[tokio::test]
    async fn dispose_aborts_background_task() {
        let client = DnsDiscoveryClient::new(test_params("localhost", Some(8080), 1)).await;
        client.dispose().await.unwrap();
        client.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn resolve_domain_deduplicates_ips() {
        let instances =
            DnsDiscoveryClient::resolve_domain("localhost", "my-api", Some(8080), IpVersion::Ipv4)
                .await
                .unwrap();
        let ips: Vec<&str> = instances
            .iter()
            .map(|instance| instance.ip.as_str())
            .collect();
        let unique_ips: HashSet<&str> = ips.iter().copied().collect();
        assert_eq!(ips.len(), unique_ips.len(), "IP 不应有重复");
    }
}
