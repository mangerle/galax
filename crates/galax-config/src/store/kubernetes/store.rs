//! Kubernetes Gateway API (`gateway.networking.k8s.io`) 声明式配置后端。
//!
//! 支持拉取 `GatewayClass`、`Gateway`、`HTTPRoute`、`GRPCRoute`、`TLSRoute`、`ReferenceGrant`
//! 与 `kubernetes.io/tls` `Secret`，并配合 [`KubernetesWatchSource`] 实现 Watch 增量同步，
//! 通过 `coordination.k8s.io/v1` `Lease` 选主仅由 Leader 副本回写 `/status`。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use galax_k8s_client::{
    K8sClientParams, K8sHttpClient, K8sHttpError, K8sWatchOutcome, MAX_K8S_LIST_PAGES,
    append_query_param,
};
use galax_model::SecretString;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use tokio::sync::Notify;

use super::compiler::{CompileOptions, GatewayApiSnapshot, compile_gateway_api_snapshot};
use super::lease::K8sLeaseElector;
use super::model::{
    GatewayClassList, GatewayClassResource, GatewayList, GatewayResource, GrpcRouteList,
    GrpcRouteResource, HttpRouteList, HttpRouteResource, ListMeta, ReferenceGrantList,
    ReferenceGrantResource, SecretList, SecretResource, TlsRouteList, TlsRouteResource,
};
use super::status::{GatewayApiStatusPlan, reconcile_gateway_api_status};
use crate::store::change::RevisionedBackend;
use crate::store::contracts::{
    ConfigBackend, ConfigModify, ConfigStoreResult, StoreError, VersionedConfig,
};

/// `KubernetesGatewayStore` 构造参数。
pub struct KubernetesGatewayParams {
    pub namespace: Option<String>,
    pub gateway_class_name: String,
    pub gateway_name: Option<String>,
    pub api_server: Option<String>,
    pub bearer_token: Option<SecretString>,
    pub ca_cert_path: Option<String>,
    pub insecure_skip_tls_verify: bool,
    pub auto_register_discovery: bool,
}

trait K8sListPage: DeserializeOwned {
    type Item;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>);
}

impl K8sListPage for GatewayClassList {
    type Item = GatewayClassResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for GatewayList {
    type Item = GatewayResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for HttpRouteList {
    type Item = HttpRouteResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for GrpcRouteList {
    type Item = GrpcRouteResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for TlsRouteList {
    type Item = TlsRouteResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for ReferenceGrantList {
    type Item = ReferenceGrantResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}
impl K8sListPage for SecretList {
    type Item = SecretResource;
    fn into_parts(self) -> (ListMeta, Vec<Self::Item>) {
        (self.metadata, self.items)
    }
}

/// Gateway API 全量监听的 7 类资源枚举（统一 Watch 协程、resourceVersion 缓存与索引）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum WatchedResource {
    GatewayClass = 0,
    Gateway = 1,
    HttpRoute = 2,
    GrpcRoute = 3,
    TlsRoute = 4,
    ReferenceGrant = 5,
    Secret = 6,
}

impl WatchedResource {
    pub(super) const ALL: [Self; 7] = [
        Self::GatewayClass,
        Self::Gateway,
        Self::HttpRoute,
        Self::GrpcRoute,
        Self::TlsRoute,
        Self::ReferenceGrant,
        Self::Secret,
    ];

    #[inline]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::GatewayClass => "GatewayClass",
            Self::Gateway => "Gateway",
            Self::HttpRoute => "HTTPRoute",
            Self::GrpcRoute => "GRPCRoute",
            Self::TlsRoute => "TLSRoute",
            Self::ReferenceGrant => "ReferenceGrant",
            Self::Secret => "TLS Secret",
        }
    }

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// 基于 Kubernetes Gateway API 的声明式配置后端。
pub struct KubernetesGatewayStore {
    k8s: K8sHttpClient,
    gateway_classes_url: String,
    gateways_url: String,
    httproutes_url: String,
    grpcroutes_url: String,
    tlsroutes_url: String,
    reference_grants_url: String,
    secrets_url: String,
    compile_opts: CompileOptions,
    lease_elector: K8sLeaseElector,
    is_leader: Arc<AtomicBool>,
    pending_status_plan: Mutex<Option<GatewayApiStatusPlan>>,
    status_notify: Notify,
    revision_seq: AtomicU64,
    last_rv_fingerprint: Mutex<Option<u64>>,
    /// 仅针对 `probe_resource_versions`（Gateway + HTTPRoute）的探测指纹，与 7 类全量指纹隔离，
    /// 避免 `poll_revision` 拿 2 类资源哈希对比 7 类资源哈希导致每轮必然误判变更。
    last_probe_fingerprint: Mutex<Option<u64>>,
    rv_cache: Mutex<[String; 7]>,
}

impl KubernetesGatewayStore {
    /// 异步构造 Kubernetes Gateway API 配置后端（支持 In-Cluster Token 自动轮换）。
    ///
    /// # Errors
    /// API Server 地址无法解析、CA 证书读取失败或 HTTP 客户端初始化失败时返回 [`StoreError::Backend`]。
    pub async fn new(params: KubernetesGatewayParams) -> ConfigStoreResult<Self> {
        let k8s = K8sHttpClient::new(K8sClientParams {
            api_server: params.api_server.as_deref(),
            bearer_token: params.bearer_token.as_ref().map(|s| s.expose_secret()),
            ca_cert_path: params.ca_cert_path.as_deref(),
            insecure_skip_tls_verify: params.insecure_skip_tls_verify,
        })
        .await
        .map_err(map_k8s_error)?;

        let ns_opt = params
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ns_segment = match ns_opt {
            Some(ns) => format!("/namespaces/{ns}"),
            None => String::new(),
        };
        let lease_ns = ns_opt.unwrap_or("default").to_string();
        let holder_id = std::env::var("POD_NAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| format!("galax-{}", std::process::id()));
        let lease_name = format!("galax-gateway-status-{}", params.gateway_class_name);

        let base = k8s.base_url();
        let gateway_classes_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1/gatewayclasses");
        let gateways_url = format!("{base}/apis/gateway.networking.k8s.io/v1{ns_segment}/gateways");
        let httproutes_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1{ns_segment}/httproutes");
        let grpcroutes_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1{ns_segment}/grpcroutes");
        let tlsroutes_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1alpha2{ns_segment}/tlsroutes");
        let reference_grants_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1beta1{ns_segment}/referencegrants");
        let secrets_url = append_query_param(
            &format!("{base}/api/v1{ns_segment}/secrets"),
            "fieldSelector",
            "type=kubernetes.io/tls",
        );

        Ok(Self {
            k8s,
            gateway_classes_url,
            gateways_url,
            httproutes_url,
            grpcroutes_url,
            tlsroutes_url,
            reference_grants_url,
            secrets_url,
            compile_opts: CompileOptions {
                gateway_class_name: params.gateway_class_name,
                gateway_name: params.gateway_name,
                namespace: params.namespace,
                api_server: params.api_server,
                bearer_token: params.bearer_token,
                ca_cert_path: params.ca_cert_path,
                insecure_skip_tls_verify: params.insecure_skip_tls_verify,
                auto_register_discovery: params.auto_register_discovery,
            },
            lease_elector: K8sLeaseElector::new(lease_ns, lease_name, holder_id),
            is_leader: Arc::new(AtomicBool::new(false)),
            pending_status_plan: Mutex::new(None),
            status_notify: Notify::new(),
            revision_seq: AtomicU64::new(0),
            last_rv_fingerprint: Mutex::new(None),
            last_probe_fingerprint: Mutex::new(None),
            rv_cache: Mutex::new(Default::default()),
        })
    }

    pub(super) fn latest_rv(&self, res: WatchedResource) -> String {
        self.rv_cache.lock()[res.index()].clone()
    }

    pub(super) fn update_rv(&self, res: WatchedResource, rv: String) {
        if !rv.is_empty() {
            self.rv_cache.lock()[res.index()] = rv;
        }
    }

    fn resource_url(&self, res: WatchedResource) -> &str {
        match res {
            WatchedResource::GatewayClass => &self.gateway_classes_url,
            WatchedResource::Gateway => &self.gateways_url,
            WatchedResource::HttpRoute => &self.httproutes_url,
            WatchedResource::GrpcRoute => &self.grpcroutes_url,
            WatchedResource::TlsRoute => &self.tlsroutes_url,
            WatchedResource::ReferenceGrant => &self.reference_grants_url,
            WatchedResource::Secret => &self.secrets_url,
        }
    }

    pub(super) async fn watch_resource_stream<F>(
        &self,
        res: WatchedResource,
        rv: &str,
        timeout_secs: u64,
        on_change: F,
    ) -> Result<K8sWatchOutcome, K8sHttpError>
    where
        F: FnMut(Option<&str>),
    {
        self.k8s
            .watch_stream(
                self.resource_url(res),
                rv,
                timeout_secs,
                res.label(),
                on_change,
            )
            .await
    }

    /// 独立周期续约 Lease（绝不执行 Status HTTP 回写，防止慢回写饿死 15s 租约引发脑裂）。
    ///
    /// 若当前副本持有 Leader 租约且存在待回写 Status 计划，仅非阻塞唤醒独立 Status 回写协程。
    pub(super) async fn renew_lease_only(&self) {
        let leader = self.lease_elector.try_acquire_or_renew(&self.k8s).await;
        self.is_leader.store(leader, Ordering::Release);
        if leader && self.pending_status_plan.lock().is_some() {
            self.status_notify.notify_one();
        }
    }

    /// 非阻塞通知独立 Status 回写协程刷新最新快照（供主 Watch 对账循环调用，绝不阻塞路由下发）。
    pub(super) fn notify_status_worker(&self) {
        if self.is_leader.load(Ordering::Acquire) {
            self.status_notify.notify_one();
        }
    }

    /// 等待新的 Status 回写触发信号。
    pub(super) async fn wait_status_notify(&self) {
        self.status_notify.notified().await;
    }

    /// 若当前副本已是 Leader，循环排空最新待回写 Status 快照（多轮合并仅回写最新状态）。
    pub(super) async fn drain_pending_status_if_leader(&self) {
        while self.is_leader.load(Ordering::Acquire) {
            let Some(plan) = self.pending_status_plan.lock().take() else {
                break;
            };
            reconcile_gateway_api_status(&self.k8s, &plan).await;
        }
    }

    /// 返回当前最后一次加载的资源版本指纹，供 Watch 协调器抑制无实质变化的重复推送。
    pub(super) fn last_fingerprint(&self) -> Option<u64> {
        *self.last_rv_fingerprint.lock()
    }

    async fn fetch_list_required<L: K8sListPage>(
        &self,
        base_url: &str,
        label: &str,
    ) -> ConfigStoreResult<(String, Vec<L::Item>)> {
        let mut all = Vec::new();
        let mut continue_token = String::new();
        let mut resource_version = String::new();
        for _ in 0..MAX_K8S_LIST_PAGES {
            let url = if continue_token.is_empty() {
                base_url.to_string()
            } else {
                append_query_param(base_url, "continue", &continue_token)
            };
            let page: L = self
                .k8s
                .get_json(&url, label)
                .await
                .map_err(map_k8s_error)?;
            let (meta, items) = page.into_parts();
            if resource_version.is_empty() {
                resource_version = meta.resource_version;
            }
            all.extend(items);
            if meta.continue_token.is_empty() {
                return Ok((resource_version, all));
            }
            continue_token = meta.continue_token;
        }
        Err(StoreError::Backend(format!(
            "拉取 Kubernetes [{label}] 达到最大分页上限 ({MAX_K8S_LIST_PAGES} 页) 仍有剩余数据，拒绝截断覆盖旧配置"
        )))
    }

    /// 拉取可选扩展 CRD 或受限资源：若集群未安装该 CRD（404）或 RBAC 禁止（403），安全降级为空列表。
    async fn fetch_list_optional<L: K8sListPage>(
        &self,
        base_url: &str,
        label: &str,
    ) -> (String, Vec<L::Item>) {
        let mut all = Vec::new();
        let mut continue_token = String::new();
        let mut resource_version = String::new();
        for _ in 0..MAX_K8S_LIST_PAGES {
            let url = if continue_token.is_empty() {
                base_url.to_string()
            } else {
                append_query_param(base_url, "continue", &continue_token)
            };
            match self.k8s.get_json::<L>(&url, label).await {
                Ok(page) => {
                    let (meta, items) = page.into_parts();
                    if resource_version.is_empty() {
                        resource_version = meta.resource_version;
                    }
                    all.extend(items);
                    if meta.continue_token.is_empty() {
                        return (resource_version, all);
                    }
                    continue_token = meta.continue_token;
                }
                Err(err) if matches!(err.status_code(), Some(403 | 404)) => {
                    log::debug!(
                        "Kubernetes 可选资源 [{label}] 不可用或未授权，降级为空列表: {err}"
                    );
                    return (String::new(), Vec::new());
                }
                Err(err) => {
                    log::warn!("拉取 Kubernetes 可选资源 [{label}] 失败，本轮降级为空列表: {err}");
                    return (String::new(), Vec::new());
                }
            }
        }
        log::warn!(
            "拉取 Kubernetes 可选资源 [{label}] 达到最大分页上限 ({MAX_K8S_LIST_PAGES} 页) 仍有剩余数据，本轮列表已截断"
        );
        (resource_version, all)
    }

    async fn probe_resource_versions(&self) -> ConfigStoreResult<u64> {
        let gw_probe_url = append_query_param(&self.gateways_url, "limit", "1");
        let hr_probe_url = append_query_param(&self.httproutes_url, "limit", "1");
        let (gw_list, hr_list) = tokio::try_join!(
            async {
                self.k8s
                    .get_json::<GatewayList>(&gw_probe_url, "Gateway 版本探测")
                    .await
                    .map_err(map_k8s_error)
            },
            async {
                self.k8s
                    .get_json::<HttpRouteList>(&hr_probe_url, "HTTPRoute 版本探测")
                    .await
                    .map_err(map_k8s_error)
            },
        )?;
        Ok(hash_resource_versions(&[
            &gw_list.metadata.resource_version,
            &hr_list.metadata.resource_version,
        ]))
    }
}

#[async_trait]
impl ConfigBackend for KubernetesGatewayStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let ((gw_rv, gateways), (hr_rv, httproutes)) = tokio::try_join!(
            self.fetch_list_required::<GatewayList>(&self.gateways_url, "Gateway 列表"),
            self.fetch_list_required::<HttpRouteList>(&self.httproutes_url, "HTTPRoute 列表"),
        )?;

        let (
            (gc_rv, gateway_classes),
            (grpc_rv, grpcroutes),
            (tls_rv, tlsroutes),
            (rg_rv, reference_grants),
            (sec_rv, secrets),
        ) = tokio::join!(
            self.fetch_list_optional::<GatewayClassList>(
                &self.gateway_classes_url,
                "GatewayClass 列表"
            ),
            self.fetch_list_optional::<GrpcRouteList>(&self.grpcroutes_url, "GRPCRoute 列表"),
            self.fetch_list_optional::<TlsRouteList>(&self.tlsroutes_url, "TLSRoute 列表"),
            self.fetch_list_optional::<ReferenceGrantList>(
                &self.reference_grants_url,
                "ReferenceGrant 列表"
            ),
            self.fetch_list_optional::<SecretList>(&self.secrets_url, "TLS Secret 列表"),
        );

        let fp =
            hash_resource_versions(&[&gw_rv, &hr_rv, &gc_rv, &grpc_rv, &tls_rv, &rg_rv, &sec_rv]);
        let probe_fp = hash_resource_versions(&[&gw_rv, &hr_rv]);
        let fp_changed = {
            let mut guard = self.last_rv_fingerprint.lock();
            let changed = *guard != Some(fp);
            *guard = Some(fp);
            changed
        };
        *self.last_probe_fingerprint.lock() = Some(probe_fp);

        // 全量 CRD 排序、域名交集、过滤器翻译与 Secret Base64 解码属 CPU 密集型计算，
        // 卸载至阻塞线程池避免大规模集群变更阻塞 Tokio 异步工作线程。
        let compile_opts = self.compile_opts.clone();
        let compiled = tokio::task::spawn_blocking(move || {
            compile_gateway_api_snapshot(
                &GatewayApiSnapshot {
                    gateway_classes: &gateway_classes,
                    gateways: &gateways,
                    httproutes: &httproutes,
                    grpcroutes: &grpcroutes,
                    tlsroutes: &tlsroutes,
                    reference_grants: &reference_grants,
                    secrets: &secrets,
                },
                &compile_opts,
            )
        })
        .await
        .map_err(|err| {
            StoreError::Backend(format!("编译 Kubernetes Gateway API 快照任务异常: {err}"))
        })?;

        let has_status = !compiled.status_plan.gateway_classes.is_empty()
            || !compiled.status_plan.gateways.is_empty()
            || !compiled.status_plan.routes.is_empty();
        if has_status && fp_changed {
            *self.pending_status_plan.lock() = Some(compiled.status_plan);
        }

        let revision = if fp_changed {
            self.revision_seq.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.revision_seq.load(Ordering::Acquire).max(1)
        };
        {
            let mut cache = self.rv_cache.lock();
            cache[WatchedResource::GatewayClass.index()] = gc_rv;
            cache[WatchedResource::Gateway.index()] = gw_rv;
            cache[WatchedResource::HttpRoute.index()] = hr_rv;
            cache[WatchedResource::GrpcRoute.index()] = grpc_rv;
            cache[WatchedResource::TlsRoute.index()] = tls_rv;
            cache[WatchedResource::ReferenceGrant.index()] = rg_rv;
            cache[WatchedResource::Secret.index()] = sec_rv;
        }
        Ok(VersionedConfig::new(compiled.config, revision))
    }

    async fn modify_all(&self, _modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        Err(StoreError::Validation(
            "Kubernetes Gateway API 配置源为只读声明式后端，请通过 kubectl 或 K8s API 修改 Gateway / Route 资源".to_string(),
        ))
    }
}

#[async_trait]
impl RevisionedBackend for KubernetesGatewayStore {
    async fn poll_revision(&self) -> ConfigStoreResult<Option<u64>> {
        let probe_fp = self.probe_resource_versions().await?;
        let changed = {
            let guard = self.last_probe_fingerprint.lock();
            *guard != Some(probe_fp)
        };
        let current = self.revision_seq.load(Ordering::Acquire);
        if changed {
            Ok(Some(current.saturating_add(1)))
        } else {
            Ok(Some(current))
        }
    }
}

fn map_k8s_error(err: K8sHttpError) -> StoreError {
    match err {
        K8sHttpError::Timeout {
            operation,
            timeout_ms,
        } => StoreError::Timeout {
            operation,
            timeout_ms,
        },
        K8sHttpError::HttpStatus { message, .. } | K8sHttpError::Other(message) => {
            StoreError::Backend(message)
        }
    }
}

fn hash_resource_versions(rvs: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for rv in rvs {
        rv.hash(&mut hasher);
        0u8.hash(&mut hasher);
    }
    hasher.finish()
}
