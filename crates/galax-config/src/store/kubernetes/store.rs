//! Kubernetes Gateway API (`gateway.networking.k8s.io/v1`) 只读声明式配置后端。

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use galax_model::SecretString;
use parking_lot::Mutex;

use super::compiler::{CompileOptions, compile_gateway_api_to_config};
use super::model::{GatewayList, HttpRouteList};
use crate::store::change::RevisionedBackend;
use crate::store::contracts::{
    ConfigBackend, ConfigModify, ConfigStoreResult, StoreError, VersionedConfig,
};

const IN_CLUSTER_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const IN_CLUSTER_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";
const K8S_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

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
    client: reqwest::Client,
    gateways_url: String,
    httproutes_url: String,
    bearer_token: Option<String>,
    compile_opts: CompileOptions,
    revision_seq: AtomicU64,
    last_rv_fingerprint: Mutex<Option<u64>>,
}

impl KubernetesGatewayStore {
    /// 构造 Kubernetes Gateway API 配置后端。
    ///
    /// # Errors
    /// API Server 地址无法解析、CA 证书读取失败或 HTTP 客户端初始化失败时返回 [`StoreError::Backend`]。
    pub fn new(params: KubernetesGatewayParams) -> ConfigStoreResult<Self> {
        let base_url = resolve_api_server(params.api_server.as_deref())?;
        let bearer_token = resolve_bearer_token(params.bearer_token.as_ref());
        let client = build_http_client(
            params.ca_cert_path.as_deref(),
            params.insecure_skip_tls_verify,
        )?;

        let ns_segment = match params
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ns) => format!("/namespaces/{ns}"),
            None => String::new(),
        };
        let trimmed = base_url.trim_end_matches('/');
        let gateways_url =
            format!("{trimmed}/apis/gateway.networking.k8s.io/v1{ns_segment}/gateways");
        let httproutes_url =
            format!("{trimmed}/apis/gateway.networking.k8s.io/v1{ns_segment}/httproutes");

        Ok(Self {
            client,
            gateways_url,
            httproutes_url,
            bearer_token,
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

    async fn fetch_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        resource_label: &str,
    ) -> ConfigStoreResult<T> {
        let mut req = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(token) = &self.bearer_token {
            req = req.bearer_auth(token);
        }

        let resp = req.send().await.map_err(|err| {
            if err.is_timeout() {
                StoreError::Timeout {
                    operation: format!("拉取 Kubernetes {resource_label}"),
                    timeout_ms: K8S_REQUEST_TIMEOUT.as_millis() as u64,
                }
            } else {
                StoreError::Backend(format!(
                    "请求 Kubernetes {resource_label} ({url}) 失败: {err}"
                ))
            }
        })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let preview: String = body.chars().take(256).collect();
            return Err(StoreError::Backend(format!(
                "拉取 Kubernetes {resource_label} 返回异常状态码 {status}，响应摘要: {preview}"
            )));
        }

        resp.json::<T>().await.map_err(|err| {
            StoreError::Backend(format!(
                "反序列化 Kubernetes {resource_label} JSON 失败: {err}"
            ))
        })
    }

    async fn probe_resource_versions(&self) -> ConfigStoreResult<u64> {
        let gw_probe_url = format!("{}?limit=1", self.gateways_url);
        let hr_probe_url = format!("{}?limit=1", self.httproutes_url);
        let (gw_list, hr_list) = tokio::try_join!(
            self.fetch_json::<GatewayList>(&gw_probe_url, "Gateway 版本探测"),
            self.fetch_json::<HttpRouteList>(&hr_probe_url, "HTTPRoute 版本探测"),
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
        let (gw_list, hr_list) = tokio::try_join!(
            self.fetch_json::<GatewayList>(&self.gateways_url, "Gateway 列表"),
            self.fetch_json::<HttpRouteList>(&self.httproutes_url, "HTTPRoute 列表"),
        )?;

        let fp = hash_resource_versions(
            &gw_list.metadata.resource_version,
            &hr_list.metadata.resource_version,
        );
        let config =
            compile_gateway_api_to_config(&gw_list.items, &hr_list.items, &self.compile_opts);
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

fn hash_resource_versions(gw_rv: &str, hr_rv: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    gw_rv.hash(&mut hasher);
    0u8.hash(&mut hasher);
    hr_rv.hash(&mut hasher);
    hasher.finish()
}

fn resolve_api_server(configured: Option<&str>) -> ConfigStoreResult<String> {
    if let Some(server) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(server.to_string());
    }
    let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
        StoreError::Backend(
            "未显式配置 Kubernetes api_server，且环境变量 KUBERNETES_SERVICE_HOST 不存在"
                .to_string(),
        )
    })?;
    let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".to_string());
    if host.contains(':') && !host.starts_with('[') {
        Ok(format!("https://[{host}]:{port}"))
    } else {
        Ok(format!("https://{host}:{port}"))
    }
}

fn resolve_bearer_token(configured: Option<&SecretString>) -> Option<String> {
    if let Some(token) = configured
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty())
    {
        return Some(token.to_string());
    }
    fs::read_to_string(IN_CLUSTER_TOKEN_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(
    ca_cert_path: Option<&str>,
    insecure_skip_tls_verify: bool,
) -> ConfigStoreResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(K8S_REQUEST_TIMEOUT)
        .danger_accept_invalid_certs(insecure_skip_tls_verify);

    let effective_ca = ca_cert_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Path::new(IN_CLUSTER_CA_PATH)
                .exists()
                .then_some(IN_CLUSTER_CA_PATH)
        });

    if let Some(path) = effective_ca {
        let pem = fs::read(path).map_err(|err| {
            StoreError::Backend(format!("读取 Kubernetes CA 根证书失败 ({path}): {err}"))
        })?;
        let cert = reqwest::Certificate::from_pem(&pem).map_err(|err| {
            StoreError::Backend(format!(
                "解析 Kubernetes CA 根证书 PEM 失败 ({path}): {err}"
            ))
        })?;
        builder = builder.add_root_certificate(cert);
    }

    builder
        .build()
        .map_err(|err| StoreError::Backend(format!("构建 Kubernetes HTTP 客户端失败: {err:#}")))
}
