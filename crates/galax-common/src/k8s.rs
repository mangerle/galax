//! Kubernetes API 公共 HTTP 客户端与自动轮换凭据提供器。
//!
//! # 设计原理（Why）
//! 将原先在 `galax-discovery` 与 `galax-config` 两处重复实现的 API Server 解析、
//! CA 根证书异步加载、`reqwest::Client` 构建与 Bearer Token 认证收敛为单一公共层：
//! - 支持 K8s 1.21+ Bound ServiceAccount Token 磁盘文件自动热刷新（60s TTL + 401 强制失效重试一次），
//!   彻底解决网关运行 1 小时后因静态缓存旧 Token 导致永久 401 的生产故障；
//! - 全程使用 `tokio::fs` 异步读取证书与 Token，杜绝在异步工作线程中阻塞磁盘 I/O；
//! - 提供统一的查询参数编码与 `continue` 分页 URL 拼接辅助，供 EndpointSlice 与 Gateway API 共用。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::StatusCode;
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
    /// 配置或凭据初始化/网络/HTTP 状态码/反序列化异常。
    Other(String),
}

impl std::fmt::Display for K8sHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout {
                operation,
                timeout_ms,
            } => write!(f, "{operation} 超时（{timeout_ms}ms）"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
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
            Err(_) => Self(TokenSource::None),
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
                            return None;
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
        let client =
            build_http_client(params.ca_cert_path, params.insecure_skip_tls_verify).await?;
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
    /// 网络超时返回 [`K8sHttpError::Timeout`]，其他网络/非 2xx 状态码/JSON 解析失败返回 [`K8sHttpError::Other`]。
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        resource_label: &str,
    ) -> Result<T, K8sHttpError> {
        for attempt in 0..2 {
            let mut req = self
                .client
                .get(url)
                .header(reqwest::header::ACCEPT, "application/json");
            if let Some(token) = self.token_provider.current_token().await {
                req = req.bearer_auth(token);
            }

            let resp = req.send().await.map_err(|err| {
                if err.is_timeout() {
                    K8sHttpError::Timeout {
                        operation: format!("拉取 Kubernetes {resource_label}"),
                        timeout_ms: K8S_REQUEST_TIMEOUT.as_millis() as u64,
                    }
                } else {
                    K8sHttpError::Other(format!(
                        "请求 Kubernetes {resource_label} ({url}) 失败: {err}"
                    ))
                }
            })?;

            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED
                && attempt == 0
                && self.token_provider.invalidate()
            {
                // 消费完 401 响应体后重读磁盘 Token 再试一次，保持连接池复用
                let _ = resp.bytes().await;
                log::info!("Kubernetes API 返回 401，已失效本地 Token 缓存并重读磁盘凭据重试");
                continue;
            }

            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let preview: String = body.chars().take(256).collect();
                return Err(K8sHttpError::Other(format!(
                    "拉取 Kubernetes {resource_label} 返回异常状态码 {status}，响应摘要: {preview}"
                )));
            }

            return resp.json::<T>().await.map_err(|err| {
                K8sHttpError::Other(format!(
                    "反序列化 Kubernetes {resource_label} JSON 失败: {err}"
                ))
            });
        }
        Err(K8sHttpError::Other(format!(
            "拉取 Kubernetes {resource_label} 鉴权重试失败"
        )))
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
) -> Result<reqwest::Client, K8sHttpError> {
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
        let pem = tokio::fs::read(path).await.map_err(|err| {
            K8sHttpError::Other(format!("读取 Kubernetes CA 根证书失败 ({path}): {err}"))
        })?;
        let cert = reqwest::Certificate::from_pem(&pem).map_err(|err| {
            K8sHttpError::Other(format!(
                "解析 Kubernetes CA 根证书 PEM 失败 ({path}): {err}"
            ))
        })?;
        builder = builder.add_root_certificate(cert);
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
