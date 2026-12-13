use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, PluginBuildContext, ServiceEndpointResolver};
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig};
use bytes::Bytes;
use http::HeaderMap;
use reqwest::Client;
use serde::Deserialize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;
use url::Url;

/// 全局流量镜像 HTTP 客户端初始化错误。
#[derive(Debug, Clone, Error)]
#[error("初始化全局流量镜像 HTTP 客户端失败: {details}")]
struct MirrorHttpClientError {
    details: String,
}

/// 流量镜像 HTTP/1 最大响应头数量上限，防止畸形影子后端响应头耗尽内存。
const MAX_MIRROR_HTTP1_HEADERS: usize = 256;

/// 全局共享流量镜像 HTTP 客户端（复用连接池与 DNS 缓存，避免多插件实例各自建池耗尽 FD）。
fn shared_mirror_client() -> std::result::Result<&'static Client, MirrorHttpClientError> {
    static CLIENT: OnceLock<std::result::Result<Client, MirrorHttpClientError>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .pool_max_idle_per_host(100)
                .http1_max_headers(MAX_MIRROR_HTTP1_HEADERS)
                .build()
                .map_err(|error| MirrorHttpClientError {
                    details: format!("{error:#}"),
                })
        })
        .as_ref()
        .map_err(MirrorHttpClientError::clone)
}

fn default_sample_rate() -> f64 {
    1.0
}

fn default_body_limit() -> usize {
    1024 * 1024 // 默认 1MB
}

fn default_timeout() -> u64 {
    5 // 默认 5 秒
}

fn default_max_concurrent_mirrors() -> usize {
    1024 // 默认最大 1024 个在途并发镜像任务
}

/// 默认必须脱敏的敏感凭据头列表 (SEC-3)
const DEFAULT_SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "proxy-authorization",
    "x-api-key",
    "x-signature",
    "x-auth-token",
];

/// 流量镜像插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficMirrorConfig {
    /// 影子服务地址（如 "http://shadow-backend:8080"）
    pub target: String,
    /// 镜像采样率（0.0 ~ 1.0），默认 1.0 全量镜像
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
    /// 是否镜像请求体（POST/PUT），默认 false（仅镜像无 body 请求）
    #[serde(default)]
    pub mirror_body: bool,
    /// 镜像请求体的最大缓冲大小（字节），默认 1MB
    #[serde(default = "default_body_limit")]
    pub body_limit: usize,
    /// 影子请求超时时间（秒），默认 5
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// 最大在途并发镜像任务数，超过时主动丢弃防止 OOM (RES-1)，默认 1024
    #[serde(default = "default_max_concurrent_mirrors")]
    pub max_concurrent_mirrors: usize,
    /// 用户自定义额外剥离的敏感头列表 (SEC-3)
    #[serde(default)]
    pub strip_headers: Vec<String>,
}

/// 暂存在 PluginCtx.protocol_state 中的镜像请求上下文。
struct MirrorPendingState {
    permit: OwnedSemaphorePermit,
    timeout: Duration,
    target_url: String,
    method: reqwest::Method,
    headers: HeaderMap,
    collector: BodyBufferCollector,
    shutdown: CancellationToken,
}

struct MirrorSendRequest {
    shutdown: CancellationToken,
    permit: OwnedSemaphorePermit,
    timeout: Duration,
    method: reqwest::Method,
    target_url: String,
    headers: HeaderMap,
    body: Option<Bytes>,
}

/// 影子服务目标：支持静态 HTTP(S) 地址或服务发现 `lb://` / `lbs://` 服务名。
#[derive(Debug, Clone)]
enum MirrorTarget {
    Direct(Url),
    LoadBalance { service: String, is_tls: bool },
}

/// 流量镜像插件：将线上真实请求异步复制一份发送给影子服务。
pub struct TrafficMirrorPlugin {
    target: MirrorTarget,
    sample_rate: f64,
    mirror_body: bool,
    body_limit: usize,
    timeout: Duration,
    semaphore: Arc<tokio::sync::Semaphore>,
    strip_headers: Vec<String>,
    /// 插件销毁或热更新淘汰时取消所有在途镜像任务，避免孤儿协程滞留
    shutdown: CancellationToken,
    /// 由构建上下文注入的负载均衡端点解析器，避免进程级全局单例串台。
    resolver: parking_lot::RwLock<Option<Arc<dyn ServiceEndpointResolver>>>,
    /// 当前网关实例共享的 Body 缓冲预算。
    body_budget: BodyBudgetCell,
    /// 最大并发镜像上限（用于构造有界分发通道容量）。
    max_concurrent: usize,
    /// 惰性初始化的有界镜像请求分发通道，彻底消除热路径 `Mutex<JoinSet>` 全局锁争用。
    dispatch_tx: std::sync::OnceLock<tokio::sync::mpsc::Sender<MirrorSendRequest>>,
}

impl Drop for TrafficMirrorPlugin {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn parse_mirror_target(raw: &str) -> anyhow::Result<MirrorTarget> {
    if let Some(service) = raw.strip_prefix("lb://") {
        let service = service.trim_end_matches('/').trim().to_string();
        if service.is_empty() {
            anyhow::bail!("影子服务地址 target [{}] 缺少服务名", raw);
        }
        return Ok(MirrorTarget::LoadBalance {
            service,
            is_tls: false,
        });
    }
    if let Some(service) = raw.strip_prefix("lbs://") {
        let service = service.trim_end_matches('/').trim().to_string();
        if service.is_empty() {
            anyhow::bail!("影子服务地址 target [{}] 缺少服务名", raw);
        }
        return Ok(MirrorTarget::LoadBalance {
            service,
            is_tls: true,
        });
    }
    let target_url = Url::parse(raw)
        .map_err(|e| anyhow::anyhow!("影子服务地址 target [{}] 无效: {:?}", raw, e))?;
    if target_url.scheme() != "http" && target_url.scheme() != "https" {
        anyhow::bail!("影子服务地址 scheme 必须为 http、https、lb 或 lbs: {}", raw);
    }
    Ok(MirrorTarget::Direct(target_url))
}

impl TrafficMirrorPlugin {
    pub fn new(config: TrafficMirrorConfig) -> anyhow::Result<Self> {
        let target = parse_mirror_target(&config.target)?;

        if !(0.0..=1.0).contains(&config.sample_rate) {
            anyhow::bail!(
                "镜像采样率 sample_rate 必须落在 [0.0, 1.0] 区间内, 当前: {}",
                config.sample_rate
            );
        }

        if config.body_limit == 0 {
            anyhow::bail!("body_limit 不能为 0");
        }

        let timeout_secs = if config.timeout_secs == 0 {
            5
        } else {
            config.timeout_secs
        };

        let max_concurrent = if config.max_concurrent_mirrors == 0 {
            1024
        } else {
            config.max_concurrent_mirrors
        };

        let strip_headers = config
            .strip_headers
            .into_iter()
            .map(|h| h.to_lowercase())
            .collect();

        // 预热全局单例客户端；初始化失败应在配置构建期显式返回错误。
        shared_mirror_client()?;

        Ok(Self {
            target,
            sample_rate: config.sample_rate,
            mirror_body: config.mirror_body,
            body_limit: config.body_limit,
            timeout: Duration::from_secs(timeout_secs),
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_concurrent)),
            strip_headers,
            shutdown: CancellationToken::new(),
            resolver: parking_lot::RwLock::new(None),
            body_budget: BodyBudgetCell::default(),
            max_concurrent,
            dispatch_tx: std::sync::OnceLock::new(),
        })
    }

    /// 构建影子请求目标完整 URL（支持静态地址与 `lb://` 服务发现解析）。
    fn build_target_url(&self, path_and_query: &str) -> Option<String> {
        let path = if path_and_query.starts_with('/') {
            path_and_query
        } else {
            ""
        };
        match &self.target {
            MirrorTarget::Direct(url) => {
                let base = url.as_str().trim_end_matches('/');
                Some(format!("{}{}", base, path))
            }
            MirrorTarget::LoadBalance { service, is_tls } => {
                let resolver = self.resolver.read().clone()?;
                let base = resolver.resolve_service_base_url(service, *is_tls)?;
                Some(format!("{}{}", base.trim_end_matches('/'), path))
            }
        }
    }

    /// 提取并清洗请求头，移除 Host 头、剥离敏感凭据 (SEC-3) 并注入 X-Mirror 标记（零小写 String 堆分配）。
    fn build_mirror_headers(&self, src_headers: &HeaderMap) -> HeaderMap {
        let mut dest = HeaderMap::with_capacity(src_headers.len() + 1);
        for (k, v) in src_headers.iter() {
            // 忽略 Host 头，由 reqwest 根据 target URL 自动设置
            if k == http::header::HOST {
                continue;
            }
            let k_str = k.as_str();
            // 敏感凭据头脱敏 (SEC-3)
            if DEFAULT_SENSITIVE_HEADERS
                .iter()
                .any(|h| k_str.eq_ignore_ascii_case(h))
                || self
                    .strip_headers
                    .iter()
                    .any(|h| k_str.eq_ignore_ascii_case(h))
            {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k_str.as_bytes()),
                reqwest::header::HeaderValue::from_bytes(v.as_bytes()),
            ) {
                dest.append(name, val);
            }
        }
        dest.insert(
            reqwest::header::HeaderName::from_static("x-mirror"),
            reqwest::header::HeaderValue::from_static("true"),
        );
        dest
    }

    /// 获取或惰性拉起后台单分发协程（持有本地 `JoinSet`，主链路仅无锁 `try_send`）。
    fn dispatcher(&self) -> &tokio::sync::mpsc::Sender<MirrorSendRequest> {
        self.dispatch_tx.get_or_init(|| {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<MirrorSendRequest>(self.max_concurrent);
            let shutdown = self.shutdown.clone();
            tokio::spawn(async move {
                let mut tasks = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            tasks.abort_all();
                            break;
                        }
                        maybe_req = rx.recv() => {
                            let Some(request) = maybe_req else {
                                break;
                            };
                            while tasks.try_join_next().is_some() {}
                            let Ok(client) = shared_mirror_client() else {
                                continue;
                            };
                            let client = client.clone();
                            tasks.spawn(async move {
                                let MirrorSendRequest {
                                    shutdown,
                                    permit,
                                    timeout,
                                    method,
                                    target_url,
                                    mut headers,
                                    body,
                                } = request;
                                let _permit = permit;
                                headers.remove(http::header::CONTENT_LENGTH);
                                headers.remove(http::header::TRANSFER_ENCODING);
                                let mut req = client
                                    .request(method, &target_url)
                                    .timeout(timeout)
                                    .headers(headers);
                                if let Some(bytes) = body {
                                    req = req.body(bytes);
                                }
                                tokio::select! {
                                    _ = shutdown.cancelled() => {
                                        log::debug!("流量镜像插件已取消，中止在途影子请求: {}", target_url);
                                    }
                                    res = req.send() => {
                                        match res {
                                            Ok(resp) => {
                                                log::debug!(
                                                    "流量镜像发送成功, target: {}, 影子响应码: {}",
                                                    target_url,
                                                    resp.status()
                                                );
                                            }
                                            Err(e) => {
                                                let kind = if e.is_dns() {
                                                    "DNS 解析异常"
                                                } else if e.is_timeout() {
                                                    "请求超时"
                                                } else {
                                                    "请求失败"
                                                };
                                                log::debug!(
                                                    "流量镜像{kind}, target: {}, 错误: {:?}",
                                                    target_url,
                                                    e
                                                );
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
            });
            tx
        })
    }

    /// 异步发送镜像请求（热路径仅无锁投递到有界通道，零全局 Mutex 争用）。
    fn spawn_send(&self, request: MirrorSendRequest) {
        if let Err(err) = self.dispatcher().try_send(request) {
            log::debug!("流量镜像分发通道已满或关闭，丢弃本次镜像: {err}");
        }
    }
}
mod filters;

impl GatewayPluginWithConfig for TrafficMirrorPlugin {
    type Config = TrafficMirrorConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        parse_mirror_target(&config.target)?;
        if !(0.0..=1.0).contains(&config.sample_rate) {
            return Err(anyhow::anyhow!(
                "镜像采样率 sample_rate 必须落在 [0.0, 1.0] 区间内, 当前: {}",
                config.sample_rate
            )
            .into());
        }
        if config.body_limit == 0 {
            return Err(anyhow::anyhow!("body_limit 不能为 0").into());
        }
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    TrafficMirrorPlugin,
    "TrafficMirror",
    "流量镜像 (TrafficMirror)",
    "将线上真实请求异步复制一份发送给影子测试服务，支持采样率与请求体镜像，主链路零阻塞。",
    "traffic"
);

#[cfg(test)]
mod tests;
