//! ExtAuthz 外部 HTTP 鉴权客户端（全局单例连接池 + 严格超时 + 有界流式读响应体）。

use std::sync::OnceLock;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::header::{HeaderName, HeaderValue};
use reqwest::Client;
use reqwest::redirect::Policy;
use thiserror::Error;
use tokio::time::Instant;

use crate::traits::ShortCircuitHeaders;

/// 外部鉴权 HTTP 响应最大允许头数量上限，防畸形后端响应头耗尽内存。
const MAX_AUTHZ_HTTP1_HEADERS: usize = 256;
/// 外部鉴权 TCP/TLS 建连超时上限，防止黑洞 IP 挂起。
const AUTHZ_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 外部鉴权 5xx 响应体排空上限（保持 HTTP/1.1 连接池复用）。
const MAX_AUTHZ_DRAIN_BYTES: usize = 16 * 1024;

/// 对错误日志/文案中的 URL 脱敏（剔除查询串与片段，防泄漏凭据参数）。
fn sanitize_endpoint_for_log(endpoint: &str) -> &str {
    endpoint.split(['?', '#']).next().unwrap_or(endpoint)
}

/// 外部鉴权调用错误（由插件顶层统一决定记录日志与降级策略，遵循禁止双重记录原则）。
#[derive(Debug, Error)]
pub(super) enum AuthzCallError {
    #[error("初始化外部鉴权 HTTP 客户端失败: {0}")]
    HttpClientInit(String),
    #[error("外部鉴权调用超时 [endpoint={endpoint}, timeout_ms={timeout_ms}]")]
    Timeout { endpoint: String, timeout_ms: u64 },
    #[error("外部鉴权 HTTP 请求失败 [endpoint={endpoint}]: {reason}")]
    HttpTransport { endpoint: String, reason: String },
    #[error("外部鉴权服务返回 5xx 异常状态 [endpoint={endpoint}, status={status}]")]
    UpstreamServerError { endpoint: String, status: u16 },
}

/// 外部鉴权标准请求快照。
pub(super) struct AuthzRequestSnapshot {
    pub method: String,
    pub path: String,
    pub host: String,
    pub client_ip: String,
    pub headers: Vec<(String, String)>,
}

/// 外部鉴权决策结果。
#[derive(Debug, Clone)]
pub(super) enum AuthzDecision {
    /// 鉴权放行：携带按白名单过滤后需注入上游的请求头。
    Allow {
        inject_headers: Vec<(HeaderName, HeaderValue)>,
    },
    /// 鉴权拒绝：携带状态码、已预构建的透传响应头切片与有界响应体（缓存命中零分配）。
    Deny {
        status: u16,
        headers: Option<ShortCircuitHeaders>,
        body: Bytes,
    },
}

/// 全局共享 HTTP 客户端（复用 TCP 连接池、禁用重定向防 SSRF 与认证头泄露）。
fn shared_http_client() -> Result<&'static Client, AuthzCallError> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(Policy::none())
                .connect_timeout(AUTHZ_CONNECT_TIMEOUT)
                .pool_max_idle_per_host(128)
                .http1_max_headers(MAX_AUTHZ_HTTP1_HEADERS)
                .build()
                .map_err(|err| format!("{err:#}"))
        })
        .as_ref()
        .map_err(|msg| AuthzCallError::HttpClientInit(msg.clone()))
}

/// 执行 HTTP 协议外部鉴权调用。
pub(super) async fn invoke_http_authz(
    endpoint: &str,
    timeout_ms: u64,
    snapshot: &AuthzRequestSnapshot,
    allowed_upstream_headers: &[HeaderName],
    allowed_client_headers_on_deny: &[HeaderName],
    max_response_body_bytes: usize,
) -> Result<AuthzDecision, AuthzCallError> {
    let client = shared_http_client()?;
    let mut req = client.get(endpoint);

    for (name, val) in &snapshot.headers {
        req = req.header(name.as_str(), val.as_str());
    }
    req = req
        .header("x-forwarded-method", snapshot.method.as_str())
        .header("x-forwarded-uri", snapshot.path.as_str());
    if !snapshot.host.is_empty() {
        req = req.header("x-forwarded-host", snapshot.host.as_str());
    }
    if !snapshot.client_ip.is_empty() {
        req = req.header("x-forwarded-for", snapshot.client_ip.as_str());
    }

    let safe_endpoint = sanitize_endpoint_for_log(endpoint);
    let timeout = Duration::from_millis(timeout_ms);
    // 统一单次总预算 deadline，确保 send + 响应体读取合计绝不超过配置的 timeout_ms。
    let deadline = Instant::now() + timeout;
    let mut resp = tokio::time::timeout_at(deadline, req.send())
        .await
        .map_err(|_| AuthzCallError::Timeout {
            endpoint: safe_endpoint.to_string(),
            timeout_ms,
        })?
        .map_err(|err| AuthzCallError::HttpTransport {
            endpoint: safe_endpoint.to_string(),
            reason: err.to_string(),
        })?;

    let status = resp.status().as_u16();
    if status >= 500 {
        drain_bounded_body(&mut resp, deadline).await;
        return Err(AuthzCallError::UpstreamServerError {
            endpoint: safe_endpoint.to_string(),
            status,
        });
    }

    if (200..300).contains(&status) {
        let inject_headers = filter_http_headers(resp.headers(), allowed_upstream_headers);
        return Ok(AuthzDecision::Allow { inject_headers });
    }

    let raw_headers = filter_http_headers(resp.headers(), allowed_client_headers_on_deny);
    let headers = (!raw_headers.is_empty()).then(|| ShortCircuitHeaders::from(raw_headers));
    let body = read_bounded_body(
        &mut resp,
        deadline,
        max_response_body_bytes,
        safe_endpoint,
        timeout_ms,
    )
    .await?;
    Ok(AuthzDecision::Deny {
        status,
        headers,
        body,
    })
}

async fn drain_bounded_body(resp: &mut reqwest::Response, deadline: Instant) {
    let mut consumed = 0usize;
    let _ = tokio::time::timeout_at(deadline, async {
        while consumed < MAX_AUTHZ_DRAIN_BYTES {
            match resp.chunk().await {
                Ok(Some(chunk)) => consumed = consumed.saturating_add(chunk.len()),
                Ok(None) | Err(_) => break,
            }
        }
    })
    .await;
}

/// 分块流式读取外部拒绝响应体，严格受 `max_bytes` 与统一 `deadline` 限制。
async fn read_bounded_body(
    resp: &mut reqwest::Response,
    deadline: Instant,
    max_bytes: usize,
    safe_endpoint: &str,
    timeout_ms: u64,
) -> Result<Bytes, AuthzCallError> {
    let mut buf = BytesMut::with_capacity(max_bytes.min(4096));
    let read_fut = async {
        while buf.len() < max_bytes {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let remain = max_bytes.saturating_sub(buf.len());
                    let take = chunk.len().min(remain);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < chunk.len() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    return Err(AuthzCallError::HttpTransport {
                        endpoint: safe_endpoint.to_string(),
                        reason: err.to_string(),
                    });
                }
            }
        }
        Ok(buf.freeze())
    };
    tokio::time::timeout_at(deadline, read_fut)
        .await
        .map_err(|_| AuthzCallError::Timeout {
            endpoint: safe_endpoint.to_string(),
            timeout_ms,
        })?
}

fn filter_http_headers(
    source: &http::HeaderMap,
    allowlist: &[HeaderName],
) -> Vec<(HeaderName, HeaderValue)> {
    if allowlist.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(allowlist.len());
    for allowed in allowlist {
        if let Some(val) = source.get(allowed) {
            out.push((allowed.clone(), val.clone()));
        }
    }
    out
}
