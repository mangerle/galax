//! Kubernetes API 公共 HTTP 客户端与自动轮换凭据提供器。
//!
//! # 设计原理（Why）
//! 将原先在 `galax-discovery` 与 `galax-config` 两处重复实现的 API Server 解析、
//! CA 根证书异步加载、`reqwest::Client` 构建与 Bearer Token 认证收敛为单一公共层：
//! - 支持 K8s 1.21+ Bound ServiceAccount Token 磁盘文件自动热刷新（60s TTL + 401 强制失效重试一次），
//!   彻底解决网关运行 1 小时后因静态缓存旧 Token 导致永久 401 的生产故障；
//! - 全程使用 `tokio::fs` 异步读取证书与 Token，杜绝在异步工作线程中阻塞磁盘 I/O；
//! - 提供统一的查询参数编码与 `continue` 分页 URL 拼接辅助，供 EndpointSlice 与 Gateway API 共用。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// K8s In-Cluster 默认 ServiceAccount Token 文件路径。
pub const IN_CLUSTER_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
/// K8s In-Cluster 默认 CA 根证书路径。
pub const IN_CLUSTER_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";
/// 单次 K8s API HTTP 请求超时时间。
pub const K8S_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// In-Cluster Token 内存缓存 TTL（远小于默认 1 小时有效期，避免高频读盘又及时感知 kubelet 轮换）。
const IN_CLUSTER_TOKEN_TTL: Duration = Duration::from_secs(60);
/// K8s 列表接口最大分页次数上限，防止异常 API Server 返回循环 `continue` 令牌导致死循环。
pub const MAX_K8S_LIST_PAGES: usize = 200;

/// K8s 客户端构建配置。
pub struct K8sClientParams<'a> {
    pub api_server: Option<&'a str>,
    pub bearer_token: Option<&'a str>,
    pub ca_cert_path: Option<&'a str>,
    pub insecure_skip_tls_verify: bool,
}

/// K8s HTTP 请求错误分类，供上层精准映射为配置存储或服务发现领域错误。
#[derive(Debug)]
pub enum K8sHttpError {
    /// 请求超时。
    Timeout { operation: String, timeout_ms: u64 },
    /// API Server 返回非 2xx HTTP 状态码（保留精确状态码供 404/409/410 分支处理）。
    HttpStatus { status: u16, message: String },
    /// 配置或凭据初始化/网络/反序列化异常。
    Other(String),
}

impl K8sHttpError {
    /// 若错误来自非 2xx HTTP 响应，返回对应状态码。
    #[inline]
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }

    #[inline]
    pub fn is_not_found(&self) -> bool {
        self.status_code() == Some(404)
    }

    #[inline]
    pub fn is_conflict(&self) -> bool {
        self.status_code() == Some(409)
    }

    #[inline]
    pub fn is_gone(&self) -> bool {
        self.status_code() == Some(410)
    }
}

impl std::fmt::Display for K8sHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout {
                operation,
                timeout_ms,
            } => write!(f, "{operation} 超时（{timeout_ms}ms）"),
            Self::HttpStatus { message, .. } => f.write_str(message),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// 单次 K8s Watch 流消费结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sWatchOutcome {
    /// 收到 ADDED / MODIFIED / DELETED 变更事件，附带最新 resourceVersion。
    Changed { resource_version: Option<String> },
    /// 仅收到 BOOKMARK 心跳或正常超时结束，无资源内容变更。
    Idle { resource_version: Option<String> },
    /// resourceVersion 已过期（HTTP 410 或 ERROR 410），调用方须重新 List。
    Expired,
}

impl std::error::Error for K8sHttpError {}

struct CachedFileToken {
    value: String,
    loaded_at: Instant,
}

enum TokenSource {
    /// 显式配置的静态 Bearer Token。
    Static(String),
    /// 从磁盘文件周期性异步刷新并在 401 时强制重载的 In-Cluster Token。
    File {
        path: PathBuf,
        cache: Mutex<Option<CachedFileToken>>,
    },
    /// 无鉴权凭据（如本地测试 Mock Server）。
    None,
}

/// 支持显式静态 Token 与 In-Cluster 磁盘自动轮换的凭据提供器。
pub struct K8sTokenProvider(TokenSource);

impl K8sTokenProvider {
    /// 根据显式配置或默认 In-Cluster Token 文件路径初始化提供器。
    pub async fn resolve(configured: Option<&str>) -> Self {
        if let Some(token) = configured.map(str::trim).filter(|s| !s.is_empty()) {
            return Self(TokenSource::Static(token.to_string()));
        }
        Self::from_file_if_exists(PathBuf::from(IN_CLUSTER_TOKEN_PATH)).await
    }

    /// 指定文件路径构造文件轮换型 Token 提供器（便于单元测试覆盖轮换场景）。
    pub async fn from_file_if_exists(path: PathBuf) -> Self {
        match tokio::fs::read_to_string(&path).await {
            Ok(raw) => {
                let trimmed = raw.trim();
                let initial = (!trimmed.is_empty()).then(|| CachedFileToken {
                    value: trimmed.to_string(),
                    loaded_at: Instant::now(),
                });
                Self(TokenSource::File {
                    path,
                    cache: Mutex::new(initial),
                })
            }
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    log::warn!(
                        "读取 Kubernetes ServiceAccount Token 文件 ({}) 失败: {err}",
                        path.display()
                    );
                }
                Self(TokenSource::None)
            }
        }
    }

    /// 获取当前有效的 Bearer Token（文件模式超过 TTL 时异步重读磁盘）。
    pub async fn current_token(&self) -> Option<String> {
        match &self.0 {
            TokenSource::Static(token) => Some(token.clone()),
            TokenSource::None => None,
            TokenSource::File { path, cache } => {
                {
                    let guard = cache.lock();
                    if let Some(ref cached) = *guard
                        && cached.loaded_at.elapsed() < IN_CLUSTER_TOKEN_TTL
                    {
                        return Some(cached.value.clone());
                    }
                }
                match tokio::fs::read_to_string(path).await {
                    Ok(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            log::warn!(
                                "Kubernetes ServiceAccount Token 文件 ({}) 暂时为空（可能正在原子轮换），沿用旧缓存",
                                path.display()
                            );
                            return cache.lock().as_ref().map(|c| c.value.clone());
                        }
                        let token = trimmed.to_string();
                        *cache.lock() = Some(CachedFileToken {
                            value: token.clone(),
                            loaded_at: Instant::now(),
                        });
                        Some(token)
                    }
                    Err(err) => {
                        log::warn!(
                            "刷新 Kubernetes ServiceAccount Token 文件 ({}) 失败，继续回退旧缓存: {}",
                            path.display(),
                            err
                        );
                        cache.lock().as_ref().map(|c| c.value.clone())
                    }
                }
            }
        }
    }

    /// 强制失效缓存（在收到 401 Unauthorized 后立即触发重读磁盘 Token）；返回 `true` 表示支持刷新重试。
    pub fn invalidate(&self) -> bool {
        match &self.0 {
            TokenSource::File { cache, .. } => {
                *cache.lock() = None;
                true
            }
            TokenSource::Static(_) | TokenSource::None => false,
        }
    }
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

    /// 发起一次 Kubernetes 流式 Watch 请求（`?watch=true&resourceVersion=...`），
    /// 收到首个有效变更事件立即返回 [`K8sWatchOutcome::Changed`]，遇到 410 返回 [`K8sWatchOutcome::Expired`]。
    pub async fn watch_once(
        &self,
        list_url: &str,
        resource_version: &str,
        timeout_secs: u64,
        resource_label: &str,
    ) -> Result<K8sWatchOutcome, K8sHttpError> {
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

            let mut resp = req.send().await.map_err(|err| {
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
                return Ok(K8sWatchOutcome::Expired);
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

            return consume_watch_stream(&mut resp, resource_label).await;
        }
        Err(K8sHttpError::Other(format!(
            "Watch Kubernetes {resource_label} 鉴权重试失败"
        )))
    }
}

/// 单行 Watch JSON 事件最大字节上限（4 MiB，防异常大对象触发内存放大）。
const MAX_WATCH_LINE_BYTES: usize = 4 * 1024 * 1024;

async fn consume_watch_stream(
    resp: &mut reqwest::Response,
    resource_label: &str,
) -> Result<K8sWatchOutcome, K8sHttpError> {
    let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut latest_rv: Option<String> = None;

    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        K8sHttpError::Other(format!(
            "读取 Kubernetes {resource_label} Watch 流失败: {err}"
        ))
    })? {
        for &byte in &chunk {
            if byte == b'\n' {
                if let Some(outcome) =
                    parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
                {
                    return Ok(outcome);
                }
                line_buf.clear();
            } else if line_buf.len() < MAX_WATCH_LINE_BYTES {
                line_buf.push(byte);
            } else {
                return Err(K8sHttpError::Other(format!(
                    "Kubernetes {resource_label} Watch 事件单行超过 {MAX_WATCH_LINE_BYTES} 字节上限，终止当前流以触发全量重新同步"
                )));
            }
        }
    }

    if !line_buf.is_empty()
        && let Some(outcome) = parse_watch_event_line(&line_buf, &mut latest_rv, resource_label)
    {
        return Ok(outcome);
    }

    Ok(K8sWatchOutcome::Idle {
        resource_version: latest_rv,
    })
}

fn parse_watch_event_line(
    line: &[u8],
    latest_rv: &mut Option<String>,
    resource_label: &str,
) -> Option<K8sWatchOutcome> {
    let Ok(text) = std::str::from_utf8(line) else {
        log::warn!("Kubernetes {resource_label} Watch 流包含非法 UTF-8 行，已跳过");
        return None;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            log::warn!("解析 Kubernetes {resource_label} Watch 事件 JSON 失败: {err}");
            return None;
        }
    };
    let event_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(rv) = val
        .get("object")
        .and_then(|o| o.get("metadata"))
        .and_then(|m| m.get("resourceVersion"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        *latest_rv = Some(rv.to_string());
    }

    match event_type {
        "ADDED" | "MODIFIED" | "DELETED" => Some(K8sWatchOutcome::Changed {
            resource_version: latest_rv.clone(),
        }),
        "ERROR" => {
            let code = val
                .get("object")
                .and_then(|o| o.get("code"))
                .and_then(|c| c.as_u64());
            if code == Some(410) {
                Some(K8sWatchOutcome::Expired)
            } else {
                let msg = val
                    .get("object")
                    .and_then(|o| o.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("未知错误");
                log::warn!(
                    "Kubernetes {resource_label} Watch 流返回 ERROR 事件 (code={code:?}): {msg}"
                );
                None
            }
        }
        _ => None,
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

    #[tokio::test]
    async fn file_token_provider_reloads_rotated_token_after_invalidation() {
        let path =
            std::env::temp_dir().join(format!("galax-k8s-token-test-{}.txt", std::process::id()));
        tokio::fs::write(&path, "token-v1\n")
            .await
            .expect("写入初始测试 Token 失败");

        let provider = K8sTokenProvider::from_file_if_exists(path.clone()).await;
        assert_eq!(provider.current_token().await.as_deref(), Some("token-v1"));

        tokio::fs::write(&path, "token-v2\n")
            .await
            .expect("写入轮换测试 Token 失败");
        assert!(provider.invalidate(), "文件模式应支持失效刷新");
        assert_eq!(provider.current_token().await.as_deref(), Some("token-v2"));

        let _ = tokio::fs::remove_file(&path).await;
    }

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
