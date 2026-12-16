use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;

use super::backend::EurekaPullBackend;
use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::{ServiceNamePolicy, ServiceScope, SourceCore, SourceIngest, SourceSpec};
use crate::{DiscoveryResult, ServiceInstance};

#[cfg(test)]
pub(crate) use super::fetch::parse_eureka_json;

/// Eureka 服务发现客户端。
///
/// 快照缓存、周期刷新、实例比较与 watch 广播全部委托给 [`SourceCore`]，
/// 本类型只保留 Eureka 协议后端装配与对外契约转发。
pub struct EurekaDiscoveryClient {
    pub(crate) core: Arc<SourceCore>,
}

/// `EurekaDiscoveryClient` 构造参数。
pub struct EurekaDiscoveryParams {
    pub id: String,
    pub service_urls: Vec<String>,
    pub refresh_interval_secs: u64,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl EurekaDiscoveryClient {
    /// 构造 Eureka 客户端并执行一次初始拉取。
    ///
    /// # Errors
    /// 全局 HTTP 客户端初始化失败时返回领域错误；远端初始拉取失败只记录告警，
    /// 不会阻止客户端构造。
    pub async fn new(params: EurekaDiscoveryParams) -> DiscoveryResult<Self> {
        let EurekaDiscoveryParams {
            id,
            service_urls,
            refresh_interval_secs,
            username,
            password,
        } = params;
        let backend = Arc::new(EurekaPullBackend::new(
            id.clone(),
            service_urls,
            username,
            password,
        )?);
        let interval =
            (refresh_interval_secs > 0).then(|| Duration::from_secs(refresh_interval_secs));
        let core = SourceCore::new(SourceSpec {
            id,
            name: "Eureka",
            scope: ServiceScope::All,
            normalizer: ServiceNamePolicy::Lowercase,
            ingest: SourceIngest::Pull { backend, interval },
        });
        core.start().await;
        Ok(Self { core })
    }
}

#[async_trait]
impl DiscoveryQuery for EurekaDiscoveryClient {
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
impl DiscoveryClient for EurekaDiscoveryClient {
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
