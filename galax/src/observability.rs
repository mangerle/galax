//! 可观测性端点应用:在独立管理端口上提供健康检查与 Prometheus 指标暴露。
//!
//! 通过实现 Pingora 的 [`ServeHttp`] trait,按请求路径分发到 `/live`、`/ready`、
//! `/health`、`/metrics` 四类端点。`/metrics` 复用 `prometheus` 全局 registry,
//! 经 `prometheus::gather()` 统一收集 Pingora 自身指标与网关自定义指标。
//!
//! 端口语义:
//! - `/live`:进程存活,能响应即 200(K8s livenessProbe);
//! - `/ready`:网关就绪(已成功应用配置),200/503(K8s readinessProbe / startupProbe);
//! - `/health`:综合健康快照(JSON),供人工排查;
//! - `/metrics`:Prometheus 文本格式指标。

use async_trait::async_trait;
use http::Response;
use pingora::apps::http_app::ServeHttp;
use pingora::protocols::http::ServerSession;
use prometheus::{Encoder, TextEncoder};
use std::sync::Arc;

use galax_config::{ConfigStoreHandle, ObservabilityConfig};
use galax_runtime_api::RuntimeReadModel;

/// 可观测性端点应用。挂载到独立管理端口,按路径分发健康检查与指标暴露。
pub struct ObservabilityApp {
    /// 网关运行时只读查询模型
    runtime: Arc<dyn RuntimeReadModel>,
    /// 动态配置仓库共享句柄，用于合并配置仓库指标
    config_store: ConfigStoreHandle,
    /// 各端点路径(来自 `observability` 配置)
    paths: ObservabilityPaths,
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
        runtime: Arc<dyn RuntimeReadModel>,
        config_store: ConfigStoreHandle,
        config: &ObservabilityConfig,
    ) -> Self {
        Self {
            runtime,
            config_store,
            paths: ObservabilityPaths {
                metrics: config.metrics_path.clone(),
                live: config.live_path.clone(),
                ready: config.ready_path.clone(),
                health: config.health_path.clone(),
            },
        }
    }

    /// `/health` 综合快照:返回 JSON,含 live/ready/版本/路由数/重建失败计数。
    fn health_snapshot(&self) -> Response<Vec<u8>> {
        let body = serde_json::json!({
            "live": true,
            "ready": self.runtime.is_ready(),
            "lifecycle": self.runtime.lifecycle().as_str(),
            "version": env!("CARGO_PKG_VERSION"),
            "route_count": self.runtime.route_count(),
            "applied_config_sequence": self.runtime.applied_config_sequence(),
            "rebuild_failures": self.runtime.rebuild_fail_count(),
        });
        json_response(&body)
    }

    /// `/metrics`:合并 Pingora 全局指标与当前网关实例 registry 后输出。
    fn metrics_response(&self) -> Response<Vec<u8>> {
        let encoder = TextEncoder::new();
        let mut metric_families = prometheus::gather();
        metric_families.extend(self.runtime.metric_families());
        if let Some(store) = self.config_store.current() {
            metric_families.extend(store.metric_families());
        }
        let mut buffer = Vec::new();
        // 编码失败时返回空 body,避免管理端口自身异常
        let _ = encoder.encode(&metric_families, &mut buffer);
        Response::builder()
            .status(200)
            .header(http::header::CONTENT_TYPE, encoder.format_type())
            .header(http::header::CONTENT_LENGTH, buffer.len())
            .body(buffer)
            .unwrap_or_else(|_| Response::new(Vec::new()))
    }
}

#[async_trait]
impl ServeHttp for ObservabilityApp {
    async fn response(&self, http_session: &mut ServerSession) -> Response<Vec<u8>> {
        let path = http_session.req_header().uri.path();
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
            self.metrics_response()
        } else {
            text_response(404, "not found")
        }
    }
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
fn json_response(body: &serde_json::Value) -> Response<Vec<u8>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(200)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}
