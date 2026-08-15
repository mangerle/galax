use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use http::HeaderMap;
use pingora::proxy::Session;
use rand::Rng;
use reqwest::Client;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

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
    client: Client,
    semaphore: Arc<tokio::sync::Semaphore>,
    target_url: String,
    method: reqwest::Method,
    headers: HeaderMap,
    body_limit: usize,
    body_buffer: Vec<u8>,
    body_exceeded: bool,
}

/// 流量镜像插件：将线上真实请求异步复制一份发送给影子服务。
pub struct TrafficMirrorPlugin {
    target: Url,
    sample_rate: f64,
    mirror_body: bool,
    body_limit: usize,
    client: Client,
    semaphore: Arc<tokio::sync::Semaphore>,
    strip_headers: Vec<String>,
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

        // 构造带有连接池的 HTTP 客户端，在请求间高效复用
        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .pool_max_idle_per_host(100)
            .build()
            .map_err(|e| anyhow::anyhow!("创建影子服务 HTTP 客户端失败: {:?}", e))?;

        let strip_headers = config
            .strip_headers
            .into_iter()
            .map(|h| h.to_lowercase())
            .collect();

        Ok(Self {
            target: target_url,
            sample_rate: config.sample_rate,
            mirror_body: config.mirror_body,
            body_limit: config.body_limit,
            client,
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_concurrent)),
            strip_headers,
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

    /// 异步发送无 body 镜像请求（使用 Semaphore 控制并发，过载时主动丢弃 RES-1）
    fn spawn_send_without_body(
        client: Client,
        semaphore: Arc<tokio::sync::Semaphore>,
        method: reqwest::Method,
        target_url: String,
        mut headers: HeaderMap,
    ) {
        let permit = match semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                log::warn!("流量镜像并发任务达到上限, 丢弃本次镜像请求: {}", target_url);
                return;
            }
        };

        headers.remove(http::header::CONTENT_LENGTH);
        headers.remove(http::header::TRANSFER_ENCODING);

        tokio::spawn(async move {
            let _permit = permit;
            let req = client.request(method, &target_url).headers(headers);
            match req.send().await {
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
        });
    }

    /// 异步发送带 body 镜像请求（使用 Semaphore 控制并发，过载时主动丢弃 RES-1）
    fn spawn_send_with_body(
        client: Client,
        semaphore: Arc<tokio::sync::Semaphore>,
        method: reqwest::Method,
        target_url: String,
        headers: HeaderMap,
        body: Vec<u8>,
    ) {
        let permit = match semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                log::warn!(
                    "带 body 流量镜像并发任务达到上限, 丢弃本次镜像请求: {}",
                    target_url
                );
                return;
            }
        };

        tokio::spawn(async move {
            let _permit = permit;
            let req = client
                .request(method, &target_url)
                .headers(headers)
                .body(body);
            match req.send().await {
                Ok(resp) => {
                    log::debug!(
                        "带 body 流量镜像发送成功, target: {}, 影子响应码: {}",
                        target_url,
                        resp.status()
                    );
                }
                Err(e) => {
                    log::warn!(
                        "带 body 流量镜像发送失败, target: {}, 错误: {:?}",
                        target_url,
                        e
                    );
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
        let headers = self.build_mirror_headers(&req_header.headers);

        // 3. 判断是否需要镜像请求体
        let has_potential_body = matches!(
            req_header.method,
            http::Method::POST | http::Method::PUT | http::Method::PATCH
        );

        if !self.mirror_body || !has_potential_body {
            // 无 body 或不镜像 body：直接 spawn 异步发送
            Self::spawn_send_without_body(
                self.client.clone(),
                self.semaphore.clone(),
                method,
                target_url,
                headers,
            );
        } else {
            // 需要镜像 body：暂存上下文到 ctx，等待 request_body_filter 收集数据
            let state = MirrorPendingState {
                client: self.client.clone(),
                semaphore: self.semaphore.clone(),
                target_url,
                method,
                headers,
                body_limit: self.body_limit,
                body_buffer: Vec::new(),
                body_exceeded: false,
            };
            ctx.set_state(state);
        }

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        if let Some(state) = ctx.get_state_mut::<MirrorPendingState>() {
            if let Some(chunk) = body {
                if !state.body_exceeded {
                    if state.body_buffer.len() + chunk.len() > state.body_limit {
                        state.body_exceeded = true;
                        state.body_buffer.clear();
                        log::warn!(
                            "流量镜像请求体超出 body_limit [{} 字节], 放弃镜像该请求体",
                            state.body_limit
                        );
                    } else {
                        state.body_buffer.extend_from_slice(chunk);
                    }
                }
            }
        }

        if end_of_stream {
            // 取出暂存状态并发射
            if let Some(st) = ctx.take_state::<MirrorPendingState>() {
                if st.body_exceeded {
                    // 超限时退化为仅镜像 headers 无 body 发送
                    Self::spawn_send_without_body(
                        st.client,
                        st.semaphore,
                        st.method,
                        st.target_url,
                        st.headers,
                    );
                } else {
                    Self::spawn_send_with_body(
                        st.client,
                        st.semaphore,
                        st.method,
                        st.target_url,
                        st.headers,
                        st.body_buffer,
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

inventory::submit! {
    &AutoPluginCreator::<TrafficMirrorPlugin>::new("TrafficMirror") as &'static dyn PluginCreator
}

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
