use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{
    BodyMemoryBudget, BodyMemoryReservation, PluginBuildContext, ServiceEndpointResolver,
};
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig};
use bytes::Bytes;
pub use galax_plugin_schema::traffic_mirror::*;
use http::HeaderMap;
use reqwest::Client;
use reqwest::redirect::Policy;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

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
                .redirect(Policy::none())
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

/// 单次镜像响应最多消费的字节数，超过后丢弃响应连接避免占用内存。
const MAX_MIRROR_DRAIN_BYTES: usize = 64 * 1024;

async fn drain_response_body(resp: &mut reqwest::Response) {
    let mut consumed = 0usize;
    while consumed < MAX_MIRROR_DRAIN_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => consumed = consumed.saturating_add(chunk.len()),
            Ok(None) | Err(_) => break,
        }
    }
}

/// 暂存在 PluginCtx 中的镜像请求上下文。
pub(crate) struct MirrorPendingState {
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
    /// 延续请求体在后台队列与异步发送期间的全局 `BodyMemoryBudget` 占用，防止脱离预算管控。
    body_reservation: Option<BodyMemoryReservation>,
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
    /// 构造期一次性注入的负载均衡端点解析器（不可变只读，无 `OnceLock` 双轨）。
    resolver: Option<Arc<dyn ServiceEndpointResolver>>,
    /// 当前网关实例共享的 Body 缓冲预算。
    body_budget: BodyMemoryBudget,
    /// 最大并发镜像上限（用于构造有界分发通道容量）。
    max_concurrent: usize,
    /// 惰性初始化的有界镜像请求分发通道，彻底消除热路径 `Mutex<JoinSet>` 全局锁争用。
    dispatch_tx: std::sync::OnceLock<tokio::sync::mpsc::Sender<MirrorSendRequest>>,
    /// 后台分发协程句柄，随插件析构中止并回收，避免裸 spawn 丢弃句柄形成不可追踪任务。
    dispatcher_handle: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for TrafficMirrorPlugin {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.dispatcher_handle.lock().take() {
            handle.abort();
        }
    }
}

impl TrafficMirrorPlugin {
    pub fn new(config: TrafficMirrorConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    /// 使用配置与网关构建上下文一次性初始化镜像插件与端点解析器。
    pub fn with_context(
        config: TrafficMirrorConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        let target = parse_mirror_target(&config.target)?;
        validate_traffic_mirror_config(&config)?;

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
            resolver: context.service_resolver(),
            body_budget: context.body_budget(),
            max_concurrent,
            dispatch_tx: std::sync::OnceLock::new(),
            dispatcher_handle: parking_lot::Mutex::new(None),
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
                let resolver = self.resolver.as_ref()?;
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
            if crate::impls::is_sensitive_header(k_str)
                || self
                    .strip_headers
                    .iter()
                    .any(|h| k_str.eq_ignore_ascii_case(h))
            {
                continue;
            }
            dest.append(k.clone(), v.clone());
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
            let handle = tokio::spawn(async move {
                let mut tasks = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => {
                            tasks.abort_all();
                            break;
                        }
                        Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                            if let Err(err) = joined && err.is_panic() {
                                log::error!("流量镜像后台发送任务发生 panic: {err}");
                            }
                        }
                        maybe_req = rx.recv() => {
                            let Some(request) = maybe_req else {
                                break;
                            };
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
                                    body_reservation,
                                } = request;
                                let _permit = permit;
                                let _body_reservation = body_reservation;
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
                                            Ok(mut resp) => {
                                                let status = resp.status();
                                                log::debug!(
                                                    "流量镜像发送成功, target: {}, 影子响应码: {}",
                                                    target_url,
                                                    status
                                                );
                                                // 有界消费影子响应体以允许连接归还连接池；超限立即丢弃
                                                // 响应并关闭连接，防止异常影子后端以大响应体拖垮内存。
                                                tokio::select! {
                                                    _ = shutdown.cancelled() => {}
                                                    _ = tokio::time::timeout(timeout, drain_response_body(&mut resp)) => {}
                                                }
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
            *self.dispatcher_handle.lock() = Some(handle);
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::with_context(config, context).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(
    TrafficMirrorPlugin,
    galax_plugin_schema::traffic_mirror::META
);

#[cfg(test)]
mod tests;
