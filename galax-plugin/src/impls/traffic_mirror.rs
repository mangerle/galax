use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
use bytes::Bytes;
use http::HeaderMap;
use pingora::proxy::Session;
use rand::Rng;
use reqwest::Client;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;
use url::Url;

/// 全局共享流量镜像 HTTP 客户端（复用连接池与 DNS 缓存，避免多插件实例各自建池耗尽 FD）。
fn shared_mirror_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .pool_max_idle_per_host(100)
            .build()
            .expect("初始化全局流量镜像 reqwest::Client 失败")
    })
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

/// 暂存在 GatewayCtx.protocol_state 中的镜像请求上下文。
struct MirrorPendingState {
    permit: OwnedSemaphorePermit,
    timeout: Duration,
    target_url: String,
    method: reqwest::Method,
    headers: HeaderMap,
    collector: BodyBufferCollector,
    shutdown: CancellationToken,
}

/// 流量镜像插件：将线上真实请求异步复制一份发送给影子服务。
pub struct TrafficMirrorPlugin {
    target: Url,
    sample_rate: f64,
    mirror_body: bool,
    body_limit: usize,
    timeout: Duration,
    semaphore: Arc<tokio::sync::Semaphore>,
    strip_headers: Vec<String>,
    /// 插件销毁或热更新淘汰时取消所有在途镜像任务，避免孤儿协程滞留
    shutdown: CancellationToken,
}

impl Drop for TrafficMirrorPlugin {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl TrafficMirrorPlugin {
    pub fn new(config: TrafficMirrorConfig) -> anyhow::Result<Self> {
        let target_url = Url::parse(&config.target).map_err(|e| {
            anyhow::anyhow!("影子服务地址 target [{}] 无效: {:?}", config.target, e)
        })?;

        if target_url.scheme() != "http" && target_url.scheme() != "https" {
            anyhow::bail!(
                "影子服务地址 scheme 必须为 http 或 https: {}",
                config.target
            );
        }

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

        // 预热全局单例客户端
        let _ = shared_mirror_client();

        Ok(Self {
            target: target_url,
            sample_rate: config.sample_rate,
            mirror_body: config.mirror_body,
            body_limit: config.body_limit,
            timeout: Duration::from_secs(timeout_secs),
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_concurrent)),
            strip_headers,
            shutdown: CancellationToken::new(),
        })
    }

    /// 构建影子请求目标完整 URL
    fn build_target_url(&self, path_and_query: &str) -> String {
        let base = self.target.as_str().trim_end_matches('/');
        let path = if path_and_query.starts_with('/') {
            path_and_query
        } else {
            ""
        };
        format!("{}{}", base, path)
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
    fn spawn_send(
        shutdown: CancellationToken,
        permit: OwnedSemaphorePermit,
        timeout: Duration,
        method: reqwest::Method,
        target_url: String,
        mut headers: HeaderMap,
        body: Option<Bytes>,
    ) {
        headers.remove(http::header::CONTENT_LENGTH);
        headers.remove(http::header::TRANSFER_ENCODING);

        let client = shared_mirror_client().clone();
        tokio::spawn(async move {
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

#[async_trait]
impl GatewayPlugin for TrafficMirrorPlugin {
    fn name(&self) -> &str {
        "TrafficMirror"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        // 1. WebSocket 请求不镜像（握手后为双向流，单向镜像无意义）
        if ctx.is_websocket {
            return Ok(PluginAction::Continue);
        }

        // 2. 采样率控制
        if self.sample_rate < 1.0 && rand::thread_rng().gen_range(0.0..1.0) >= self.sample_rate {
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
        let target_url = self.build_target_url(path_and_query);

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
            Self::spawn_send(
                self.shutdown.clone(),
                permit,
                self.timeout,
                method,
                target_url,
                headers,
                None,
            );
        } else {
            // 需要镜像 body：暂存上下文到 ctx，等待 request_body_filter_sync 收集数据
            let state = MirrorPendingState {
                permit,
                timeout: self.timeout,
                target_url,
                method,
                headers,
                collector: BodyBufferCollector::new(self.body_limit),
                shutdown: self.shutdown.clone(),
            };
            ctx.set_state(state);
        }

        Ok(PluginAction::Continue)
    }

    fn is_sync_request_body_filter(&self) -> bool {
        true
    }

    fn request_body_filter_sync(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<MirrorPendingState>() else {
            return Ok(PluginAction::Continue);
        };

        match state.collector.tap_chunk(body.as_ref(), end_of_stream) {
            BufferResult::Buffering => {}
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "流量镜像请求体累计 [{}] 超出 body_limit [{} 字节], 放弃镜像该请求体",
                    current_len,
                    limit
                );
                if end_of_stream && let Some(st) = ctx.take_state::<MirrorPendingState>() {
                    Self::spawn_send(
                        st.shutdown,
                        st.permit,
                        st.timeout,
                        st.method,
                        st.target_url,
                        st.headers,
                        None,
                    );
                }
            }
            BufferResult::Completed(collected) => {
                if let Some(st) = ctx.take_state::<MirrorPendingState>() {
                    Self::spawn_send(
                        st.shutdown,
                        st.permit,
                        st.timeout,
                        st.method,
                        st.target_url,
                        st.headers,
                        Some(collected),
                    );
                }
            }
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for TrafficMirrorPlugin {
    type Config = TrafficMirrorConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(TrafficMirrorPlugin, "TrafficMirror");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_traffic_mirror_config_deserialization() {
        let json = serde_json::json!({
            "target": "http://127.0.0.1:9090",
            "sample_rate": 0.5,
            "mirror_body": true,
            "body_limit": 2048,
            "timeout_secs": 3,
            "max_concurrent_mirrors": 512,
            "strip_headers": ["x-custom-secret"]
        });
        let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.target, "http://127.0.0.1:9090");
        assert_eq!(config.sample_rate, 0.5);
        assert!(config.mirror_body);
        assert_eq!(config.body_limit, 2048);
        assert_eq!(config.timeout_secs, 3);
        assert_eq!(config.max_concurrent_mirrors, 512);
        assert_eq!(config.strip_headers, vec!["x-custom-secret"]);
    }

    #[test]
    fn test_traffic_mirror_default_config() {
        let json = serde_json::json!({
            "target": "http://shadow-host:8080"
        });
        let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.sample_rate, 1.0);
        assert!(!config.mirror_body);
        assert_eq!(config.body_limit, 1024 * 1024);
        assert_eq!(config.timeout_secs, 5);
        assert_eq!(config.max_concurrent_mirrors, 1024);
        assert!(config.strip_headers.is_empty());
    }

    #[test]
    fn test_traffic_mirror_invalid_target() {
        let json = serde_json::json!({
            "target": "ftp://invalid-target:21"
        });
        let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
        let plugin = TrafficMirrorPlugin::new(config);
        assert!(plugin.is_err());
    }

    #[test]
    fn test_traffic_mirror_invalid_sample_rate() {
        let json = serde_json::json!({
            "target": "http://127.0.0.1:8080",
            "sample_rate": 1.5
        });
        let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
        let plugin = TrafficMirrorPlugin::new(config);
        assert!(plugin.is_err());
    }

    #[test]
    fn test_build_target_url() {
        let config = TrafficMirrorConfig {
            target: "http://shadow.example.com:8080/prefix".to_string(),
            sample_rate: 1.0,
            mirror_body: false,
            body_limit: 1024,
            timeout_secs: 5,
            max_concurrent_mirrors: 1024,
            strip_headers: Vec::new(),
        };
        let plugin = TrafficMirrorPlugin::new(config).unwrap();
        assert_eq!(
            plugin.build_target_url("/api/v1/users?page=1"),
            "http://shadow.example.com:8080/prefix/api/v1/users?page=1"
        );
    }

    #[test]
    fn test_traffic_mirror_sensitive_headers_stripping() {
        let config = TrafficMirrorConfig {
            target: "http://shadow.example.com".to_string(),
            sample_rate: 1.0,
            mirror_body: false,
            body_limit: 1024,
            timeout_secs: 5,
            max_concurrent_mirrors: 1024,
            strip_headers: vec!["x-custom-token".to_string()],
        };
        let plugin = TrafficMirrorPlugin::new(config).unwrap();

        let mut src_headers = HeaderMap::new();
        src_headers.insert("Content-Type", "application/json".parse().unwrap());
        src_headers.insert("Authorization", "Bearer sensitive-jwt".parse().unwrap());
        src_headers.insert("Cookie", "session_id=12345".parse().unwrap());
        src_headers.insert("X-API-Key", "secret-key".parse().unwrap());
        src_headers.insert("X-Custom-Token", "custom-secret".parse().unwrap());
        src_headers.insert("Host", "example.com".parse().unwrap());

        let mirrored = plugin.build_mirror_headers(&src_headers);
        assert!(mirrored.get("Host").is_none());
        assert!(mirrored.get("Authorization").is_none());
        assert!(mirrored.get("Cookie").is_none());
        assert!(mirrored.get("X-API-Key").is_none());
        assert!(mirrored.get("X-Custom-Token").is_none());
        assert_eq!(mirrored.get("Content-Type").unwrap(), "application/json");
        assert_eq!(mirrored.get("x-mirror").unwrap(), "true");
    }
}
