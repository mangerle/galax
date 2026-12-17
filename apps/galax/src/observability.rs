//! 可观测性端点应用:在独立管理端口上提供健康检查、Prometheus 指标与节点内部运行态查询。

use async_trait::async_trait;
use http::Response;
use pingora::apps::http_app::ServeHttp;
use pingora::protocols::http::ServerSession;
use prometheus::{Encoder, TextEncoder};
use std::sync::Arc;

use crate::node_runtime_api::NodeRuntimeApi;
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
    // 编码失败时返回空 body,避免管理端口自身异常
    let _ = encoder.encode(&metric_families, &mut buffer);
    (encoder.format_type().to_string(), buffer)
}

#[async_trait]
impl ServeHttp for ObservabilityApp {
    async fn response(&self, http_session: &mut ServerSession) -> Response<Vec<u8>> {
        let path = http_session.req_header().uri.path();
        let query = http_session.req_header().uri.query();
        if path.starts_with(paths::PREFIX) {
            let headers = http_session.req_header().headers.clone();
            return self.node_runtime_api.response(path, query, &headers).await;
        }
        if path == self.paths.live.as_str() {
            // liveness:进程存活即 200,最轻量
            text_response(200, "ok")
        } else if path == self.paths.ready.as_str() {
            // readiness:已成功应用配置才放行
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
