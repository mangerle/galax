//! 可观测性端点应用:在独立管理端口上提供健康检查、Prometheus 指标与节点内部运行态查询。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::Response;
use pingora::apps::{HttpPersistentSettings, HttpServerApp, ReusedHttpStream};
use pingora::http::ResponseHeader;
use pingora::protocols::http::ServerSession;
use pingora::server::ShutdownWatch;
use prometheus::{Encoder, TextEncoder};
use tokio::sync::Semaphore;
use tokio_util::bytes::Bytes;

/// 单节点最大并发 Tap SSE 订阅数，防止挂起客户端长期激活数据面全量打点。
const MAX_NODE_TAP_SUBSCRIBERS: usize = 4;
/// 可观测性端口请求头读取超时。
const OBS_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// 可观测性端口 Tap SSE 帧写出超时（超时即断开并释放 `TapSubscription`）。
const TAP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// 普通可观测性端点（健康检查、指标等）HTTP Keep-Alive 空闲保持秒数。
const OBS_KEEPALIVE_SECS: u64 = 60;
/// 单条 Tap SSE 订阅最大持续时长。
const TAP_MAX_DURATION: Duration = Duration::from_secs(30 * 60);

use crate::node_runtime_api::NodeRuntimeApi;
use galax_common::tap::TapFilter;
use galax_common::{ConfigApplyFailure, SystemInfo, paths};
use galax_config::{ConfigViewHandle, ObservabilityConfig};
use galax_core::Gateway;
use galax_model::SecretString;

/// 可观测性端点应用所需的节点运行元数据。
pub struct ObservabilityRuntimeInfo {
    pub system_info: SystemInfo,
    pub node_token: SecretString,
}

/// 可观测性端点应用。挂载到独立管理端口,按路径分发健康检查与指标暴露。
pub struct ObservabilityApp {
    /// 网关运行时只读查询模型
    runtime: Arc<Gateway>,
    /// 动态配置仓库只读共享句柄，用于合并配置仓库指标
    config_view: ConfigViewHandle,
    /// 各端点路径(来自 `observability` 配置)
    paths: ObservabilityPaths,
    /// 节点内部运行态只读接口
    node_runtime_api: NodeRuntimeApi,
    /// Tap SSE 并发订阅闸，防止异常连接堆积放大数据面开销
    tap_semaphore: Arc<Semaphore>,
}

struct ObservabilityPaths {
    metrics: String,
    live: String,
    ready: String,
    health: String,
}

impl ObservabilityApp {
    /// 构造可观测性端点应用。`config` 决定各端点路径。
    pub fn new(
        runtime: Arc<Gateway>,
        config_view: ConfigViewHandle,
        config: &ObservabilityConfig,
        runtime_info: ObservabilityRuntimeInfo,
    ) -> Self {
        let node_runtime_api = NodeRuntimeApi::new(
            runtime.clone(),
            config_view.clone(),
            runtime_info.system_info,
            runtime_info.node_token,
        );
        Self {
            runtime,
            config_view,
            paths: ObservabilityPaths {
                metrics: config.metrics_path.clone(),
                live: config.live_path.clone(),
                ready: config.ready_path.clone(),
                health: config.health_path.clone(),
            },
            node_runtime_api,
            tap_semaphore: Arc::new(Semaphore::new(MAX_NODE_TAP_SUBSCRIBERS)),
        }
    }

    /// `/health` 综合快照:返回 JSON,含 live/ready/版本/路由数/配置发布状态摘要。
    fn health_snapshot(&self) -> Response<Vec<u8>> {
        let status = self.runtime.config_apply_status(None);
        let last_failure = health_failure_summary(status.last_failure.as_ref());
        let body = serde_json::json!({
            "live": true,
            "ready": self.runtime.is_ready(),
            "lifecycle": self.runtime.lifecycle().as_str(),
            "version": env!("CARGO_PKG_VERSION"),
            "route_count": self.runtime.route_count(),
            "applied_local_revision": self.runtime.applied_local_revision(),
            "active_generation": status.active_generation,
            "last_success_generation": status.last_success_generation,
            "last_success_revision": status.last_success_revision,
            "config_state": status.state.as_str(),
            "pending_dimensions": status.pending_dimensions,
            "last_failure": last_failure,
            "rebuild_failures": self.runtime.rebuild_fail_count(),
        });
        json_response(&body)
    }

    /// `/metrics`:将 Prometheus 指标采集与文本编码卸载至阻塞线程池，避免高基数路由场景阻塞工作线程。
    async fn metrics_response(&self) -> Response<Vec<u8>> {
        let runtime = Arc::clone(&self.runtime);
        let config_view = self.config_view.clone();
        match tokio::task::spawn_blocking(move || encode_metrics_payload(&runtime, &config_view))
            .await
        {
            Ok((content_type, buffer)) => Response::builder()
                .status(200)
                .header(http::header::CONTENT_TYPE, content_type)
                .header(http::header::CONTENT_LENGTH, buffer.len())
                .body(buffer)
                .unwrap_or_else(|_| Response::new(Vec::new())),
            Err(error) => {
                log::warn!("可观测性 /metrics 异步编码任务异常: {}", error);
                text_response(500, "metrics encoding failed")
            }
        }
    }
}

/// 采集全局与实例级 Prometheus 指标并编码为文本字节流（运行于阻塞线程池）。
fn encode_metrics_payload(runtime: &Gateway, config_view: &ConfigViewHandle) -> (String, Vec<u8>) {
    let encoder = TextEncoder::new();
    let mut metric_families = prometheus::gather();
    metric_families.extend(runtime.metric_families());
    if let Some(view) = config_view.current() {
        metric_families.extend(view.metric_families());
    }
    let mut buffer = Vec::with_capacity(metric_families.len().saturating_mul(256));
    if let Err(err) = encoder.encode(&metric_families, &mut buffer) {
        log::warn!("可观测性 /metrics 文本编码失败: {err}");
    }
    (encoder.format_type().to_string(), buffer)
}

impl ObservabilityApp {
    /// 处理常规一次性 HTTP 响应端点（健康检查、指标、节点内部运行态快照）。
    async fn handle_unary_response(&self, http_session: &mut ServerSession) -> Response<Vec<u8>> {
        let req = http_session.req_header();
        let path = req.uri.path();
        let query = req.uri.query();
        if path.starts_with(paths::PREFIX) {
            return self
                .node_runtime_api
                .response(path, query, &req.headers)
                .await;
        }
        if path == self.paths.live.as_str() {
            text_response(200, "ok")
        } else if path == self.paths.ready.as_str() {
            if self.runtime.is_ready() {
                text_response(200, "ready")
            } else {
                text_response(503, "not ready")
            }
        } else if path == self.paths.health.as_str() {
            self.health_snapshot()
        } else if path == self.paths.metrics.as_str() {
            self.metrics_response().await
        } else {
            text_response(404, "not found")
        }
    }

    /// 处理 `GET /internal/tap` 实时流量透视 SSE 流（受令牌鉴权、并发上限、写超时与最大时长保护）。
    async fn handle_tap_sse(&self, http: &mut ServerSession, shutdown: &ShutdownWatch) {
        let req = http.req_header();
        if req.method != http::Method::GET {
            let resp = text_response(405, "仅支持 GET 请求");
            let _ = write_http_response(http, resp).await;
            return;
        }
        if !self.node_runtime_api.authorize_node(&req.headers) {
            let resp = text_response(401, "节点内部接口鉴权失败");
            let _ = write_http_response(http, resp).await;
            return;
        }
        let Ok(_permit) = self.tap_semaphore.clone().try_acquire_owned() else {
            let resp = text_response(429, "节点实时流量透视并发订阅数已达上限");
            let _ = write_http_response(http, resp).await;
            return;
        };

        let filter = parse_tap_filter(req.uri.query());
        let Ok(mut header) = ResponseHeader::build(200, Some(4)) else {
            return;
        };
        let _ = header.insert_header("content-type", "text/event-stream; charset=utf-8");
        let _ = header.insert_header("cache-control", "no-cache");
        let _ = header.insert_header("connection", "close");
        let _ = header.insert_header("x-accel-buffering", "no");

        if !matches!(
            tokio::time::timeout(
                TAP_WRITE_TIMEOUT,
                http.write_response_header(Box::new(header))
            )
            .await,
            Ok(Ok(()))
        ) {
            return;
        }
        if !write_tap_chunk(http, Bytes::from_static(b": galax tap connected\n\n")).await {
            return;
        }

        let mut sub = self.runtime.subscribe_tap();
        let mut shutdown_rx = shutdown.clone();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let max_deadline = tokio::time::sleep(TAP_MAX_DURATION);
        tokio::pin!(max_deadline);

        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = &mut max_deadline => {
                    break;
                }
                _ = heartbeat.tick() => {
                    if !write_tap_chunk(http, Bytes::from_static(b": keepalive\n\n")).await {
                        break;
                    }
                }
                maybe_ev = sub.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    if !filter.matches(&ev) {
                        continue;
                    }
                    let Ok(json_line) = serde_json::to_string(&*ev) else {
                        continue;
                    };
                    let mut frame = Vec::with_capacity(json_line.len().saturating_add(8));
                    frame.extend_from_slice(b"data: ");
                    frame.extend_from_slice(json_line.as_bytes());
                    frame.extend_from_slice(b"\n\n");
                    if !write_tap_chunk(http, Bytes::from(frame)).await {
                        break;
                    }
                }
            }
        }
        let _ = tokio::time::timeout(
            TAP_WRITE_TIMEOUT,
            http.write_response_body(Bytes::new(), true),
        )
        .await;
    }
}

/// 带写超时保护地写出单个 SSE 数据帧，返回是否成功。
async fn write_tap_chunk(http: &mut ServerSession, chunk: Bytes) -> bool {
    matches!(
        tokio::time::timeout(TAP_WRITE_TIMEOUT, http.write_response_body(chunk, false)).await,
        Ok(Ok(()))
    )
}

#[async_trait]
impl HttpServerApp for ObservabilityApp {
    async fn process_new_http(
        self: &Arc<Self>,
        mut http: ServerSession,
        shutdown: &ShutdownWatch,
    ) -> Option<ReusedHttpStream> {
        let read_res = {
            let mut shutdown_rx = shutdown.clone();
            let read_fut = tokio::time::timeout(OBS_READ_TIMEOUT, http.read_request());
            tokio::pin!(read_fut);
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return None;
                        }
                    }
                    res = &mut read_fut => break res,
                }
            }
        };
        match read_res {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) | Ok(Err(_)) | Err(_) => return None,
        }

        if http.req_header().uri.path() == paths::TAP {
            self.handle_tap_sse(&mut http, shutdown).await;
            return None;
        }

        if *shutdown.borrow() {
            http.set_keepalive(None);
        } else {
            http.set_keepalive(Some(OBS_KEEPALIVE_SECS));
        }

        let resp = self.handle_unary_response(&mut http).await;
        if !matches!(
            tokio::time::timeout(TAP_WRITE_TIMEOUT, write_http_response(&mut http, resp)).await,
            Ok(Ok(()))
        ) {
            return None;
        }
        let persistent_settings = HttpPersistentSettings::for_session(&http);
        match tokio::time::timeout(TAP_WRITE_TIMEOUT, http.finish()).await {
            Ok(Ok(Some(stream))) => Some(ReusedHttpStream::from_reusable_stream(
                stream,
                persistent_settings,
            )),
            Ok(Ok(None)) => None,
            Ok(Err(error)) => {
                log::debug!("可观测性连接结束复用失败: {error}");
                None
            }
            Err(_) => {
                log::debug!("可观测性连接 finish 超时，放弃复用");
                None
            }
        }
    }
}

async fn write_http_response(
    http: &mut ServerSession,
    resp: Response<Vec<u8>>,
) -> pingora::Result<()> {
    let status = resp.status().as_u16();
    let mut header = ResponseHeader::build(status, Some(resp.headers().len()))?;
    for (k, v) in resp.headers() {
        header.append_header(k.clone(), v.as_bytes())?;
    }
    let body = Bytes::from(resp.into_body());
    http.write_response_header(Box::new(header)).await?;
    http.write_response_body(body, true).await?;
    Ok(())
}

fn parse_tap_filter(query: Option<&str>) -> TapFilter {
    let mut filter = TapFilter::default();
    let Some(q) = query else {
        return filter;
    };
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.as_ref() {
            "route" => filter.route = Some(val.to_string()),
            "method" => filter.method = Some(val.to_string()),
            "status_min" => filter.status_min = val.parse::<u16>().ok(),
            "header" => {
                if let Some((hn, hv)) = val.split_once('=') {
                    filter.header_name = Some(hn.trim().to_string());
                    if !hv.trim().is_empty() {
                        filter.header_value = Some(hv.trim().to_string());
                    }
                } else {
                    filter.header_name = Some(val.to_string());
                }
            }
            _ => {}
        }
    }
    filter
}

/// 将最近发布失败投影为无鉴权 `/health` 使用的脱敏摘要。
///
/// 仅保留失败分类、脱敏中文摘要、尝试修订号与发生时间；完整原始错误与实体级 root
/// 路径明细仅通过需节点令牌鉴权的内部运行态接口提供给管理控制台。
fn health_failure_summary(failure: Option<&ConfigApplyFailure>) -> serde_json::Value {
    failure
        .map(|failure| {
            serde_json::json!({
                "category": failure.category,
                "summary": failure.category.summary_zh(),
                "attempted_revision": failure.attempted_revision,
                "occurred_at_ms": failure.occurred_at_ms,
            })
        })
        .unwrap_or(serde_json::Value::Null)
}

/// 构造纯文本响应。
fn text_response(status: u16, body: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(http::header::CONTENT_LENGTH, body.len())
        .body(body.as_bytes().to_vec())
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

/// 构造 JSON 响应。
pub(crate) fn json_response(body: &serde_json::Value) -> Response<Vec<u8>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(200)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::PortInfo;

    #[test]
    fn test_health_failure_summary_redacts_entity_paths() {
        let failure = ConfigApplyFailure {
            category: galax_common::ConfigApplyFailureCategory::StaticSiteRootNotFound,
            message: "静态站点 [broken] 的 root 目录 [/data/secret] 不存在".to_string(),
            attempted_revision: 2,
            occurred_at_ms: 1_700_000_000_000,
            entities: vec![galax_common::ConfigApplyEntityFailure {
                entity_type: galax_common::ConfigApplyEntityKind::StaticSite,
                entity_id: "broken".to_string(),
                reason: "目录不存在".to_string(),
                detail: Some("/data/secret".to_string()),
            }],
        };
        let summary = health_failure_summary(Some(&failure));
        assert_eq!(summary["category"], "static_site_root_not_found");
        assert_eq!(summary["summary"], "静态站点 root 目录不存在");
        assert!(summary.get("entities").is_none());
        assert!(summary.get("message").is_none());
        let text = summary.to_string();
        assert!(
            !text.contains("broken") && !text.contains("/data/secret"),
            "/health 失败摘要不得泄漏站点 ID 或宿主机路径: {text}"
        );
        assert!(health_failure_summary(None).is_null());
    }

    #[tokio::test]
    async fn test_metrics_response_encodes_off_async_worker() {
        let gateway = Arc::new(
            Gateway::new(
                galax_model::RuntimeConfig::default(),
                galax_model::TimeoutConfig::default(),
                None,
            )
            .unwrap(),
        );
        let config_view = ConfigViewHandle::default();
        let system_info = SystemInfo {
            version: "0.7.0-test".to_string(),
            build_profile: "debug".to_string(),
            started_at_ms: 0,
            http: PortInfo {
                enabled: true,
                port: 8080,
            },
            tls: PortInfo {
                enabled: false,
                port: 8443,
            },
            observability: PortInfo {
                enabled: true,
                port: 9000,
            },
            pingora_threads: Some(2),
            connect_timeout_secs: None,
            read_timeout_secs: None,
            write_timeout_secs: None,
            idle_timeout_secs: None,
            tcp_keepalive_idle_secs: None,
            tcp_keepalive_interval_secs: None,
            tcp_keepalive_count: None,
            dynamic_route: false,
            dynamic_config_type: "File".to_string(),
            dynamic_config_detail: "test.yaml".to_string(),
            discovery_types: vec![],
            log_level: "info".to_string(),
            log_format: "compact".to_string(),
        };
        let app = ObservabilityApp::new(
            gateway,
            config_view,
            &ObservabilityConfig::default(),
            ObservabilityRuntimeInfo {
                system_info,
                node_token: "test-token".to_string().into(),
            },
        );
        let resp = app.metrics_response().await;
        assert_eq!(resp.status(), 200);
        assert!(
            resp.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/plain"))
        );
    }
}
