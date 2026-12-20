//! Kubernetes EndpointSlice 服务发现客户端实现。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;

use super::fetch::{K8sApiConnection, K8sConnParams, build_k8s_connection, fetch_endpointslices};
use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::{
    PullBackend, ServiceNamePolicy, ServiceScope, SourceCore, SourceIngest, SourceSpec,
};
use crate::{DiscoveryResult, ServiceInstance};

/// `KubernetesDiscoveryClient` 构造参数。
pub struct KubernetesDiscoveryParams {
    pub id: String,
    pub namespace: Option<String>,
    pub label_selector: Option<String>,
    pub api_server: Option<String>,
    pub bearer_token: Option<String>,
    pub ca_cert_path: Option<String>,
    pub insecure_skip_tls_verify: bool,
    pub refresh_interval_secs: u64,
}

struct KubernetesPullBackend {
    id: String,
    conn: K8sApiConnection,
}

#[async_trait]
impl PullBackend for KubernetesPullBackend {
    async fn pull(&self) -> DiscoveryResult<HashMap<String, Vec<ServiceInstance>>> {
        fetch_endpointslices(&self.id, &self.conn).await
    }
}

/// Kubernetes EndpointSlice 服务发现客户端。
///
/// 快照缓存、实例增量 diff、周期调度与 `watch::Receiver` 推送全部复用 [`SourceCore`]，
/// 本类型仅负责组装 K8s EndpointSlice 拉取后端与转发发现契约。
pub struct KubernetesDiscoveryClient {
    core: Arc<SourceCore>,
}

impl KubernetesDiscoveryClient {
    /// 构造 Kubernetes EndpointSlice 客户端并执行一次初始同步。
    ///
    /// # Errors
    /// 当 API Server 地址不可解析、CA 证书读取失败或 HTTP 客户端初始化失败时返回领域错误；
    /// 远端首次网络拉取失败由 [`SourceCore`] 降级告警并在后续周期自动恢复。
    pub async fn new(params: KubernetesDiscoveryParams) -> DiscoveryResult<Self> {
        let conn = build_k8s_connection(K8sConnParams {
            source_id: &params.id,
            namespace: params.namespace.as_deref(),
            label_selector: params.label_selector.as_deref(),
            api_server: params.api_server.as_deref(),
            bearer_token: params.bearer_token.as_deref(),
            ca_cert_path: params.ca_cert_path.as_deref(),
            insecure_skip_tls_verify: params.insecure_skip_tls_verify,
        })
        .await?;
        let backend = Arc::new(KubernetesPullBackend {
            id: params.id.clone(),
            conn,
        });
        let interval = (params.refresh_interval_secs > 0)
            .then(|| Duration::from_secs(params.refresh_interval_secs));
        let core = SourceCore::new(SourceSpec {
            id: params.id,
            name: "Kubernetes",
            scope: ServiceScope::All,
            normalizer: ServiceNamePolicy::Identity,
            ingest: SourceIngest::Pull { backend, interval },
        });
        core.start().await;
        Ok(Self { core })
    }
}

#[async_trait]
impl DiscoveryQuery for KubernetesDiscoveryClient {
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
impl DiscoveryClient for KubernetesDiscoveryClient {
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
