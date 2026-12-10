use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, PluginBuildContext, ServiceEndpointResolver};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginErrorPolicy,
    PluginPhase, PluginPhases,
};
use bytes::Bytes;
use http::HeaderMap;
use pingora::proxy::Session;
use rand::Rng;
use reqwest::Client;
use serde::Deserialize;
use std::str::FromStr;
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

/// 全局共享流量镜像 HTTP 客户端（复用连接池与 DNS 缓存，避免多插件实例各自建池耗尽 FD）。
fn shared_mirror_client() -> std::result::Result<&'static Client, MirrorHttpClientError> {
    static CLIENT: OnceLock<std::result::Result<Client, MirrorHttpClientError>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .pool_max_idle_per_host(100)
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
    /// 在途镜像请求任务集合，插件淘汰时统一取消与中止。
    tasks: parking_lot::Mutex<tokio::task::JoinSet<()>>,
}

impl Drop for TrafficMirrorPlugin {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.tasks.lock().abort_all();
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
            tasks: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
            body_budget: BodyBudgetCell::default(),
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

    /// 提取并清洗请求头，移除 Host 头、剥离敏感凭据 (SEC-3) 并注入 X-Mirror 标记
    fn build_mirror_headers(&self, src_headers: &HeaderMap) -> HeaderMap {
        let mut dest = HeaderMap::new();
        for (k, v) in src_headers.iter() {
            let k_str = k.as_str().to_lowercase();
            // 忽略 Host 头，由 reqwest 根据 target URL 自动设置
            if k == http::header::HOST {
                continue;
            }
            // 敏感凭据头脱敏 (SEC-3)
            if DEFAULT_SENSITIVE_HEADERS.contains(&k_str.as_str())
                || self.strip_headers.iter().any(|h| h == &k_str)
            {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_str().as_bytes()),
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

    /// 异步发送镜像请求（受 `CancellationToken` 生命周期约束，剥离冲突长度头）。
    fn spawn_send(&self, request: MirrorSendRequest) {
        let MirrorSendRequest {
            shutdown,
            permit,
            timeout,
            method,
            target_url,
            mut headers,
            body,
        } = request;
        headers.remove(http::header::CONTENT_LENGTH);
        headers.remove(http::header::TRANSFER_ENCODING);

        let client = match shared_mirror_client() {
            Ok(client) => client.clone(),
            Err(error) => {
                log::warn!("流量镜像客户端不可用，跳过本次镜像: {error}");
                return;
            }
        };
        let mut tasks = self.tasks.lock();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let _permit = permit;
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
                            log::warn!("流量镜像发送失败, target: {}, 错误: {:?}", target_url, e);
                        }
                    }
                }
            }
        });
    }
}
impl GatewayPlugin for TrafficMirrorPlugin {
    fn name(&self) -> &str {
        "TrafficMirror"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::Request | PluginPhase::RequestBody => PluginErrorPolicy::FailOpen,
            _ => phase.default_error_policy(),
        }
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        *self.resolver.write() = context.service_resolver();
        self.body_budget.set(context.body_budget());
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 1. WebSocket 请求不镜像（握手后为双向流，单向镜像无意义）
            if ctx.is_websocket {
                return Ok(PluginAction::Continue);
            }

            // 2. 采样率控制
            if self.sample_rate < 1.0 && rand::thread_rng().gen_range(0.0..1.0) >= self.sample_rate
            {
                return Ok(PluginAction::Continue);
            }

            let req_header = session.req_header();
            let method_str = req_header.method.as_str();
            let method = match reqwest::Method::from_str(method_str) {
                Ok(m) => m,
                Err(_) => return Ok(PluginAction::Continue),
            };

            // 拼接路径与 Query
            let path_and_query = req_header
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or_else(|| req_header.uri.path());
            let Some(target_url) = self.build_target_url(path_and_query) else {
                log::debug!("流量镜像未解析到可用健康实例，跳过本次镜像");
                return Ok(PluginAction::Continue);
            };

            // 前置并发准入控制：在缓冲请求体之前申请 Semaphore 许可，过载时直接跳过镜像，
            // 彻底避免为待丢弃的请求白白分配最大 1MB 请求体缓冲。
            let permit = match self.semaphore.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    log::warn!("流量镜像并发任务达到上限, 跳过本次镜像请求: {}", target_url);
                    return Ok(PluginAction::Continue);
                }
            };

            let headers = self.build_mirror_headers(&req_header.headers);

            // 3. 判断是否需要镜像请求体
            let has_potential_body = matches!(
                req_header.method,
                http::Method::POST | http::Method::PUT | http::Method::PATCH
            );

            if !self.mirror_body || !has_potential_body {
                // 无 body 或不镜像 body：直接 spawn 异步发送
                self.spawn_send(MirrorSendRequest {
                    shutdown: self.shutdown.clone(),
                    permit,
                    timeout: self.timeout,
                    method,
                    target_url,
                    headers,
                    body: None,
                });
            } else {
                // 需要镜像 body：暂存上下文到 ctx，等待 request_body_filter_sync 收集数据
                let state = MirrorPendingState {
                    permit,
                    timeout: self.timeout,
                    target_url,
                    method,
                    headers,
                    collector: BodyBufferCollector::with_budget(
                        self.body_limit,
                        self.body_budget.get(),
                    ),
                    shutdown: self.shutdown.clone(),
                };
                ctx.set_state(state);
            }

            Ok(PluginAction::Continue)
        })())
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let Some(state) = ctx.get_state_mut::<MirrorPendingState>() else {
                return Ok(PluginAction::Continue);
            };

            match state.collector.tap_chunk(body.as_ref(), end_of_stream) {
                BufferResult::Buffering => {}
                BufferResult::BudgetExhausted => {
                    log::debug!("流量镜像全局 Body 缓冲内存配额耗尽, 放弃本次镜像并释放并发信号量");
                    let _ = ctx.take_state::<MirrorPendingState>();
                }
                BufferResult::Exceeded { current_len, limit } => {
                    log::debug!(
                        "流量镜像请求体累计 [{}] 超出 body_limit [{} 字节], 放弃本次镜像并释放并发信号量",
                        current_len,
                        limit
                    );
                    let _ = ctx.take_state::<MirrorPendingState>();
                }
                BufferResult::Completed(collected) => {
                    if let Some(st) = ctx.take_state::<MirrorPendingState>() {
                        self.spawn_send(MirrorSendRequest {
                            shutdown: st.shutdown,
                            permit: st.permit,
                            timeout: st.timeout,
                            method: st.method,
                            target_url: st.target_url,
                            headers: st.headers,
                            body: Some(collected),
                        });
                    }
                }
            }

            Ok(PluginAction::Continue)
        })())
    }
}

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
