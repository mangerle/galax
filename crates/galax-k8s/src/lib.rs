//! Kubernetes API 公共 HTTP 客户端与自动轮换凭据提供器。
//!
//! # 设计原理（Why）
//! 将原先在 `galax-discovery` 与 `galax-config` 两处重复实现的 API Server 解析、
//! CA 根证书异步加载、`reqwest::Client` 构建与 Bearer Token 认证收敛为单一公共层：
//! - 支持 K8s 1.21+ Bound ServiceAccount Token 磁盘文件自动热刷新（60s TTL + 401 强制失效重试一次），
//!   彻底解决网关运行 1 小时后因静态缓存旧 Token 导致永久 401 的生产故障；
//! - 全程使用 `tokio::fs` 异步读取证书与 Token，杜绝在异步工作线程中阻塞磁盘 I/O；
//! - 按 `error` / `token` / `watch` 拆分职责，支持持续消费长连接 Watch 流并保证 HTTP 410 连接复用。

mod error;
#[cfg(feature = "gateway-api")]
pub mod gateway;
mod token;
mod watch;

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use error::K8sHttpError;
pub use token::K8sTokenProvider;
pub use watch::K8sWatchOutcome;

/// K8s In-Cluster 默认 ServiceAccount Token 文件路径。
pub const IN_CLUSTER_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
/// K8s In-Cluster 默认 CA 根证书路径。
pub const IN_CLUSTER_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";
/// 单次 K8s API HTTP 请求超时时间。
pub const K8S_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// K8s 列表接口最大分页次数上限，防止异常 API Server 返回循环 `continue` 令牌导致死循环。
pub const MAX_K8S_LIST_PAGES: usize = 200;

/// K8s 客户端构建配置。
pub struct K8sClientParams<'a> {
    pub api_server: Option<&'a str>,
    pub bearer_token: Option<&'a str>,
    pub ca_cert_path: Option<&'a str>,
    pub insecure_skip_tls_verify: bool,
}

/// 统一的 Kubernetes API 异步 HTTP 客户端（复用单连接池与自动轮换凭据）。
pub struct K8sHttpClient {
    client: reqwest::Client,
    base_url: String,
    token_provider: K8sTokenProvider,
}

impl K8sHttpClient {
    /// 异步构建 Kubernetes API 客户端（含 API Server 地址解析、CA 证书异步读取与 Token 初始化）。
    ///
    /// # Errors
    /// API Server 地址无法解析、CA 证书读取/解析失败或 HTTP 客户端初始化失败时返回 [`K8sHttpError::Other`]。
    pub async fn new(params: K8sClientParams<'_>) -> Result<Self, K8sHttpError> {
        let base_url = resolve_api_server(params.api_server)?;
        let token_provider = K8sTokenProvider::resolve(params.bearer_token).await;
        // 复用单一连接池，普通请求与长连接 Watch 均通过每请求 `.timeout(...)` 独立设限。
        let client = build_http_client(
            params.ca_cert_path,
            params.insecure_skip_tls_verify,
            Some(K8S_REQUEST_TIMEOUT),
        )
        .await?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token_provider,
        })
    }

    /// 返回规范化（无尾斜杠）的 Kubernetes API Server 基地址。
    #[inline]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 发起 GET JSON 请求；若 In-Cluster Token 收到 401，自动失效缓存重读磁盘并重试一次。
    ///
    /// # Errors
    /// 网络超时返回 [`K8sHttpError::Timeout`]，非 2xx 返回 [`K8sHttpError::HttpStatus`]，其余返回 [`K8sHttpError::Other`]。
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        self.request_json::<(), T>(Method::GET, url, None, None, resource_label)
            .await
    }

    /// 发起 GET JSON 请求，404 NotFound 时返回 `Ok(None)`（适用于可选 CRD 或 Lease 探测）。
    pub async fn get_json_opt<T: DeserializeOwned>(
        &self,
        url: &str,
        resource_label: &str,
    ) -> Result<Option<T>, K8sHttpError> {
        match self.get_json::<T>(url, resource_label).await {
            Ok(v) => Ok(Some(v)),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// 发起 `PATCH`（`application/merge-patch+json`）请求，常用于更新 K8s 资源 `/status` 子资源。
    pub async fn patch_merge_json<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        self.request_json(
            Method::PATCH,
            url,
            Some("application/merge-patch+json"),
            Some(body),
            resource_label,
        )
        .await
    }

    /// 发起 `POST` JSON 请求（常用于创建 `Lease` 等资源）。
    pub async fn post_json<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        self.request_json(
            Method::POST,
            url,
            Some("application/json"),
            Some(body),
            resource_label,
        )
        .await
    }

    /// 发起 `PUT` JSON 请求（常用于带 `resourceVersion` 乐观锁更新 `Lease`）。
    pub async fn put_json<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        self.request_json(
            Method::PUT,
            url,
            Some("application/json"),
            Some(body),
            resource_label,
        )
        .await
    }

    async fn request_json<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        content_type: Option<&str>,
        body: Option<&B>,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        let payload = match body {
            Some(b) => Some(serde_json::to_vec(b).map_err(|err| {
                K8sHttpError::Other(format!(
                    "序列化 Kubernetes {resource_label} JSON 失败: {err}"
                ))
            })?),
            None => None,
        };

        for attempt in 0..2 {
            let mut req = self
                .client
                .request(method.clone(), url)
                .header(reqwest::header::ACCEPT, "application/json");
            if let Some(ct) = content_type {
                req = req.header(reqwest::header::CONTENT_TYPE, ct);
            }
            if let Some(bytes) = &payload {
                req = req.body(bytes.clone());
            }
            if let Some(token) = self.token_provider.current_token().await {
                req = req.bearer_auth(token);
            }

            let resp = req.send().await.map_err(|err| {
                if err.is_timeout() {
                    K8sHttpError::Timeout {
                        operation: format!("{method} Kubernetes {resource_label}"),
                        timeout_ms: K8S_REQUEST_TIMEOUT.as_millis() as u64,
                    }
                } else {
                    K8sHttpError::Other(format!(
                        "{method} Kubernetes {resource_label} ({url}) 失败: {err}"
                    ))
                }
            })?;

            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED
                && attempt == 0
                && self.token_provider.invalidate()
            {
                let _ = resp.bytes().await;
                log::info!("Kubernetes API 返回 401，已失效本地 Token 缓存并重读磁盘凭据重试");
                continue;
            }

            if !status.is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                let preview: String = body_text.chars().take(256).collect();
                return Err(K8sHttpError::HttpStatus {
                    status: status.as_u16(),
                    message: format!(
                        "{method} Kubernetes {resource_label} 返回异常状态码 {status}，响应摘要: {preview}"
                    ),
                });
            }

            return resp.json::<T>().await.map_err(|err| {
                K8sHttpError::Other(format!(
                    "反序列化 Kubernetes {resource_label} JSON 失败: {err}"
                ))
            });
        }
        Err(K8sHttpError::Other(format!(
            "{method} Kubernetes {resource_label} 鉴权重试失败"
        )))
    }

    async fn open_watch_response(
        &self,
        list_url: &str,
        resource_version: &str,
        timeout_secs: u64,
        resource_label: &str,
    ) -> Result<Option<reqwest::Response>, K8sHttpError> {
        let mut watch_url = append_query_param(list_url, "watch", "true");
        if !resource_version.is_empty() {
            watch_url = append_query_param(&watch_url, "resourceVersion", resource_version);
        }
        watch_url = append_query_param(&watch_url, "timeoutSeconds", &timeout_secs.to_string());
        watch_url = append_query_param(&watch_url, "allowWatchBookmarks", "true");

        let req_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        for attempt in 0..2 {
            let mut req = self
                .client
                .get(&watch_url)
                .timeout(req_timeout)
                .header(reqwest::header::ACCEPT, "application/json");
            if let Some(token) = self.token_provider.current_token().await {
                req = req.bearer_auth(token);
            }

            let resp = req.send().await.map_err(|err| {
                if err.is_timeout() {
                    K8sHttpError::Timeout {
                        operation: format!("Watch Kubernetes {resource_label}"),
                        timeout_ms: req_timeout.as_millis() as u64,
                    }
                } else {
                    K8sHttpError::Other(format!(
                        "Watch Kubernetes {resource_label} ({watch_url}) 失败: {err}"
                    ))
                }
            })?;

            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED
                && attempt == 0
                && self.token_provider.invalidate()
            {
                let _ = resp.bytes().await;
                continue;
            }
            if status == StatusCode::GONE {
                // 消费 410 响应体，保证 HTTP/1.1 底层连接可回到连接池复用
                let _ = resp.bytes().await;
                return Ok(None);
            }
            if !status.is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                let preview: String = body_text.chars().take(256).collect();
                return Err(K8sHttpError::HttpStatus {
                    status: status.as_u16(),
                    message: format!(
                        "Watch Kubernetes {resource_label} 返回异常状态码 {status}，响应摘要: {preview}"
                    ),
                });
            }

            return Ok(Some(resp));
        }
        Err(K8sHttpError::Other(format!(
            "Watch Kubernetes {resource_label} 鉴权重试失败"
        )))
    }

    /// 发起一次持续消费的 Kubernetes 流式 Watch 请求：
    /// 每次收到 `ADDED`/`MODIFIED`/`DELETED` 事件立即调用 `on_change` 回调而不断流，
    /// 直至服务端自然超时结束或返回 410 过期。
    pub async fn watch_stream<F>(
        &self,
        list_url: &str,
        resource_version: &str,
        timeout_secs: u64,
        resource_label: &str,
        on_change: F,
    ) -> Result<K8sWatchOutcome, K8sHttpError>
    where
        F: FnMut(Option<&str>),
    {
        let Some(mut resp) = self
            .open_watch_response(list_url, resource_version, timeout_secs, resource_label)
            .await?
        else {
            return Ok(K8sWatchOutcome::Expired);
        };
        watch::consume_watch_stream_continuous(&mut resp, resource_label, on_change).await
    }

    /// 发起一次 Kubernetes 流式 Watch 请求（`?watch=true&resourceVersion=...`），
    /// 收到首个有效变更事件立即返回 [`K8sWatchOutcome::Changed`]，遇到 410 返回 [`K8sWatchOutcome::Expired`]。
    pub async fn watch_once(
        &self,
        list_url: &str,
        resource_version: &str,
        timeout_secs: u64,
        resource_label: &str,
    ) -> Result<K8sWatchOutcome, K8sHttpError> {
        let Some(mut resp) = self
            .open_watch_response(list_url, resource_version, timeout_secs, resource_label)
            .await?
        else {
            return Ok(K8sWatchOutcome::Expired);
        };
        watch::consume_watch_stream_once(&mut resp, resource_label).await
    }
}

/// 解析 Kubernetes API Server 基地址（显式配置优先，否则读取 In-Cluster 环境变量）。
pub fn resolve_api_server(configured: Option<&str>) -> Result<String, K8sHttpError> {
    if let Some(server) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(server.to_string());
    }
    let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
        K8sHttpError::Other(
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

async fn build_http_client(
    ca_cert_path: Option<&str>,
    insecure_skip_tls_verify: bool,
    timeout: Option<Duration>,
) -> Result<reqwest::Client, K8sHttpError> {
    let mut builder =
        reqwest::Client::builder().danger_accept_invalid_certs(insecure_skip_tls_verify);
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }

    let explicit_ca = ca_cert_path.map(str::trim).filter(|s| !s.is_empty());
    let effective_ca = if let Some(path) = explicit_ca {
        Some(path)
    } else if tokio::fs::try_exists(IN_CLUSTER_CA_PATH)
        .await
        .unwrap_or(false)
    {
        Some(IN_CLUSTER_CA_PATH)
    } else {
        None
    };

    if let Some(path) = effective_ca {
        let pem = tokio::fs::read(path).await.map_err(|err| {
            K8sHttpError::Other(format!("读取 Kubernetes CA 根证书失败 ({path}): {err}"))
        })?;
        // 使用 from_pem_bundle 支持 K8s CA 轮换期间的多张根证书共存。
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| {
            K8sHttpError::Other(format!(
                "解析 Kubernetes CA 根证书 PEM Bundle 失败 ({path}): {err}"
            ))
        })?;
        if certs.is_empty() {
            return Err(K8sHttpError::Other(format!(
                "Kubernetes CA 根证书文件不含任何有效证书 ({path})"
            )));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    builder
        .build()
        .map_err(|err| K8sHttpError::Other(format!("构建 Kubernetes HTTP 客户端失败: {err:#}")))
}

/// 最小百分比编码，用于安全拼接 `labelSelector` / `continue` 查询参数。
pub fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 向基础 URL 安全追加一个查询参数（自动判断使用 `?` 还是 `&`）。
pub fn append_query_param(base_url: &str, key: &str, value: &str) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}{key}={}", encode_query_component(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_query_param_handles_existing_query_string() {
        assert_eq!(
            append_query_param("https://k8s/api", "continue", "abc+1"),
            "https://k8s/api?continue=abc%2B1"
        );
        assert_eq!(
            append_query_param("https://k8s/api?labelSelector=a%3Db", "continue", "tok2"),
            "https://k8s/api?labelSelector=a%3Db&continue=tok2"
        );
    }
}
