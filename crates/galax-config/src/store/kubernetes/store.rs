//! Kubernetes Gateway API (`gateway.networking.k8s.io/v1`) 只读声明式配置后端。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use galax_common::k8s::{
    K8sClientParams, K8sHttpClient, K8sHttpError, MAX_K8S_LIST_PAGES, append_query_param,
};
use galax_model::SecretString;
use parking_lot::Mutex;

use super::compiler::{CompileOptions, compile_gateway_api_to_config};
use super::model::{GatewayList, GatewayResource, HttpRouteList, HttpRouteResource};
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

/// 基于 Kubernetes Gateway API 的只读配置后端。
///
/// 实现 [`ConfigBackend`] 与 [`RevisionedBackend`]，与现有 [`PollingSource`](crate::store::PollingSource)
/// 和 [`CachedConfigStore`](crate::store::CachedConfigStore) 无缝协同，实现单二进制 K8s Gateway API 热更新。
pub struct KubernetesGatewayStore {
    k8s: K8sHttpClient,
    gateways_url: String,
    httproutes_url: String,
    compile_opts: CompileOptions,
    revision_seq: AtomicU64,
    last_rv_fingerprint: Mutex<Option<u64>>,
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

        let ns_segment = match params
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ns) => format!("/namespaces/{ns}"),
            None => String::new(),
        };
        let base = k8s.base_url();
        let gateways_url = format!("{base}/apis/gateway.networking.k8s.io/v1{ns_segment}/gateways");
        let httproutes_url =
            format!("{base}/apis/gateway.networking.k8s.io/v1{ns_segment}/httproutes");

        Ok(Self {
            k8s,
            gateways_url,
            httproutes_url,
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
            revision_seq: AtomicU64::new(0),
            last_rv_fingerprint: Mutex::new(None),
        })
    }

    async fn fetch_all_gateways(&self) -> ConfigStoreResult<(String, Vec<GatewayResource>)> {
        let mut all = Vec::new();
        let mut continue_token = String::new();
        let mut resource_version = String::new();
        for _ in 0..MAX_K8S_LIST_PAGES {
            let url = if continue_token.is_empty() {
                self.gateways_url.clone()
            } else {
                append_query_param(&self.gateways_url, "continue", &continue_token)
            };
            let page: GatewayList = self
                .k8s
                .get_json(&url, "Gateway 列表")
                .await
                .map_err(map_k8s_error)?;
            if resource_version.is_empty() {
                resource_version = page.metadata.resource_version;
            }
            all.extend(page.items);
            if page.metadata.continue_token.is_empty() {
                break;
            }
            continue_token = page.metadata.continue_token;
        }
        Ok((resource_version, all))
    }

    async fn fetch_all_httproutes(&self) -> ConfigStoreResult<(String, Vec<HttpRouteResource>)> {
        let mut all = Vec::new();
        let mut continue_token = String::new();
        let mut resource_version = String::new();
        for _ in 0..MAX_K8S_LIST_PAGES {
            let url = if continue_token.is_empty() {
                self.httproutes_url.clone()
            } else {
                append_query_param(&self.httproutes_url, "continue", &continue_token)
            };
            let page: HttpRouteList = self
                .k8s
                .get_json(&url, "HTTPRoute 列表")
                .await
                .map_err(map_k8s_error)?;
            if resource_version.is_empty() {
                resource_version = page.metadata.resource_version;
            }
            all.extend(page.items);
            if page.metadata.continue_token.is_empty() {
                break;
            }
            continue_token = page.metadata.continue_token;
        }
        Ok((resource_version, all))
    }

    async fn probe_resource_versions(&self) -> ConfigStoreResult<u64> {
        let gw_probe_url = format!("{}?limit=1", self.gateways_url);
        let hr_probe_url = format!("{}?limit=1", self.httproutes_url);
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
        Ok(hash_resource_versions(
            &gw_list.metadata.resource_version,
            &hr_list.metadata.resource_version,
        ))
    }
}

#[async_trait]
impl ConfigBackend for KubernetesGatewayStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let ((gw_rv, gateways), (hr_rv, httproutes)) =
            tokio::try_join!(self.fetch_all_gateways(), self.fetch_all_httproutes())?;

        let fp = hash_resource_versions(&gw_rv, &hr_rv);
        let config = compile_gateway_api_to_config(&gateways, &httproutes, &self.compile_opts);
        let revision = self.revision_seq.fetch_add(1, Ordering::AcqRel) + 1;
        *self.last_rv_fingerprint.lock() = Some(fp);
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all(&self, _modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        Err(StoreError::Validation(
            "Kubernetes Gateway API 配置源为只读声明式后端，请通过 kubectl 或 K8s API 修改 Gateway / HTTPRoute 资源".to_string(),
        ))
    }
}

#[async_trait]
impl RevisionedBackend for KubernetesGatewayStore {
    async fn poll_revision(&self) -> ConfigStoreResult<Option<u64>> {
        let fp = self.probe_resource_versions().await?;
        let changed = {
            let guard = self.last_rv_fingerprint.lock();
            *guard != Some(fp)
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
        K8sHttpError::Other(msg) => StoreError::Backend(msg),
    }
}

fn hash_resource_versions(gw_rv: &str, hr_rv: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    gw_rv.hash(&mut hasher);
    0u8.hash(&mut hasher);
    hr_rv.hash(&mut hasher);
    hasher.finish()
}
