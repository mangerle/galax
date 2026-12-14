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
use galax_core::Gateway;

/// 可观测性端点应用。挂载到独立管理端口,按路径分发健康检查与指标暴露。
pub struct ObservabilityApp {
    /// 网关运行时只读查询模型
    runtime: Arc<Gateway>,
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
        runtime: Arc<Gateway>,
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
            "applied_local_revision": self.runtime.applied_local_revision(),
            "rebuild_failures": self.runtime.rebuild_fail_count(),
        });
        json_response(&body)
    }

    /// `/metrics`:将 Prometheus 指标采集与文本编码卸载至阻塞线程池，避免高基数路由场景阻塞工作线程。
    async fn metrics_response(&self) -> Response<Vec<u8>> {
        let runtime = Arc::clone(&self.runtime);
        let config_store = self.config_store.clone();
        match tokio::task::spawn_blocking(move || encode_metrics_payload(&runtime, &config_store))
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
fn encode_metrics_payload(
    runtime: &Gateway,
    config_store: &ConfigStoreHandle,
) -> (String, Vec<u8>) {
    let encoder = TextEncoder::new();
    let mut metric_families = prometheus::gather();
    metric_families.extend(runtime.metric_families());
    if let Some(store) = config_store.current() {
        metric_families.extend(store.metric_families());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_metrics_response_encodes_off_async_worker() {
        let lb_registry = Arc::new(galax_lb::LoadBalancerRegistry::new(
            std::collections::HashMap::new(),
        ));
        let gateway = Arc::new(
            Gateway::new(
                lb_registry,
                galax_model::RuntimeConfig::default(),
                galax_model::TimeoutConfig::default(),
                None,
            )
            .unwrap(),
        );
        let config_store = ConfigStoreHandle::default();
        let app = ObservabilityApp::new(gateway, config_store, &ObservabilityConfig::default());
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
