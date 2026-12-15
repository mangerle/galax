//! 可观测性端点应用:在独立管理端口上提供健康检查、Prometheus 指标与节点内部运行态查询。

use async_trait::async_trait;
use http::Response;
use pingora::apps::http_app::ServeHttp;
use pingora::protocols::http::ServerSession;
use prometheus::{Encoder, TextEncoder};
use std::sync::{Arc, OnceLock};

use galax_config::{ConfigStoreHandle, ObservabilityConfig};
use galax_console_server::SystemInfo;
use galax_console_server::runtime::{LocalRuntimeView, NodeSelector, RuntimeView, paths};
use galax_core::Gateway;

/// 可观测性端点应用所需的节点运行元数据。
pub struct ObservabilityRuntimeInfo {
    pub system_info: SystemInfo,
    pub node_token: String,
}

/// 可观测性端点应用。挂载到独立管理端口,按路径分发健康检查与指标暴露。
pub struct ObservabilityApp {
    /// 网关运行时只读查询模型
    runtime: Arc<Gateway>,
    /// 动态配置仓库共享句柄，用于合并配置仓库指标
    config_store: ConfigStoreHandle,
    /// 各端点路径(来自 `observability` 配置)
    paths: ObservabilityPaths,
    runtime_info: ObservabilityRuntimeInfo,
    /// 节点内部运行态接口的本地视图（配置仓库就绪后惰性初始化）
    local_view: OnceLock<Arc<LocalRuntimeView>>,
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
        runtime_info: ObservabilityRuntimeInfo,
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
            runtime_info,
            local_view: OnceLock::new(),
        }
    }

    fn local_view(&self) -> Option<Arc<LocalRuntimeView>> {
        if let Some(view) = self.local_view.get() {
            return Some(view.clone());
        }
        let store = self.config_store.current()?;
        let view = Arc::new(LocalRuntimeView::new(
            self.runtime.clone(),
            store,
            Arc::new(self.runtime_info.system_info.clone()),
        ));
        let _ = self.local_view.set(view);
        self.local_view.get().cloned()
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

    fn authorize_node(&self, headers: &http::HeaderMap) -> bool {
        if self.runtime_info.node_token.is_empty() {
            return false;
        }
        headers
            .get(paths::NODE_TOKEN_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == self.runtime_info.node_token)
    }

    async fn internal_runtime_response(
        &self,
        path: &str,
        query: Option<&str>,
        headers: &http::HeaderMap,
    ) -> Response<Vec<u8>> {
        if !self.authorize_node(headers) {
            return json_error_response(401, "节点内部接口鉴权失败");
        }
        let Some(view) = self.local_view() else {
            return json_error_response(503, "网关配置尚未就绪");
        };
        match path {
            paths::SYSTEM_INFO => runtime_json(view.system_info(&NodeSelector::Latest).await),
            paths::METRICS => runtime_json(view.metrics(&NodeSelector::Latest).await),
            paths::SERVICE_NAMES => runtime_json(view.service_names(&NodeSelector::Latest).await),
            paths::DISCOVERY_ACTIVE => runtime_json(
                view.discovery_active_ids(&NodeSelector::Latest)
                    .await
                    .map(|ids| ids.into_iter().collect::<Vec<_>>()),
            ),
            paths::MCP_RUNTIME => {
                runtime_json(view.mcp_runtime_statuses(&NodeSelector::Latest).await)
            }
            paths::SERVICES => {
                let params = parse_query(query);
                let keyword = params.get("keyword").map(String::as_str);
                let force_refresh = params
                    .get("force_refresh")
                    .is_some_and(|value| matches!(value.as_str(), "true" | "1"));
                runtime_json(
                    view.services(&NodeSelector::Latest, keyword, force_refresh)
                        .await,
                )
            }
            paths::MCP_TOOLS => {
                let params = parse_query(query);
                let Some(service_id) = params.get("id") else {
                    return json_error_response(400, "缺少查询参数 id");
                };
                runtime_json(view.mcp_tools(&NodeSelector::Latest, service_id).await)
            }
            _ => json_error_response(404, "节点内部接口不存在"),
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
        let query = http_session.req_header().uri.query();
        if path.starts_with(paths::PREFIX) {
            let headers = http_session.req_header().headers.clone();
            return self.internal_runtime_response(path, query, &headers).await;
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

fn parse_query(query: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut params = std::collections::HashMap::new();
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            params.insert(key.into_owned(), value.into_owned());
        }
    }
    params
}

fn runtime_json<T: serde::Serialize>(result: anyhow::Result<T>) -> Response<Vec<u8>> {
    match result {
        Ok(value) => match serde_json::to_value(value) {
            Ok(value) => json_response(&value),
            Err(error) => json_error_response(500, &format!("序列化运行态数据失败: {error}")),
        },
        Err(error) => json_error_response(500, &format!("节点运行态查询失败: {error}")),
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

fn json_error_response(status: u16, message: &str) -> Response<Vec<u8>> {
    let body = serde_json::json!({ "error": message });
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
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
        let system_info = SystemInfo {
            node_id: "test-node".to_string(),
            node_api_url: "http://127.0.0.1:9000".to_string(),
            version: "0.7.0-test".to_string(),
            build_profile: "debug".to_string(),
            started_at_ms: 0,
            http: galax_console_server::PortInfo {
                enabled: true,
                port: 8080,
            },
            tls: galax_console_server::PortInfo {
                enabled: false,
                port: 8443,
            },
            observability: galax_console_server::PortInfo {
                enabled: true,
                port: 9000,
            },
            console_port: 9001,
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
            config_store,
            &ObservabilityConfig::default(),
            ObservabilityRuntimeInfo {
                system_info,
                node_token: "test-token".to_string(),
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

#[cfg(test)]
mod internal_endpoint_tests {
    use super::*;
    use galax_config::FileConfigStore;

    fn test_system_info() -> SystemInfo {
        SystemInfo {
            node_id: "test-node".to_string(),
            node_api_url: "http://127.0.0.1:9000".to_string(),
            version: "0.7.0-test".to_string(),
            build_profile: "debug".to_string(),
            started_at_ms: 0,
            http: galax_console_server::PortInfo {
                enabled: true,
                port: 8080,
            },
            tls: galax_console_server::PortInfo {
                enabled: false,
                port: 8443,
            },
            observability: galax_console_server::PortInfo {
                enabled: true,
                port: 9000,
            },
            console_port: 9001,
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
        }
    }

    #[tokio::test]
    async fn internal_runtime_endpoints_require_token_and_return_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "galax_observability_test_{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store: Arc<dyn galax_config::ConfigStore> =
            Arc::new(FileConfigStore::new(&path).expect("文件配置源应创建成功"));
        let config_store = ConfigStoreHandle::default();
        config_store.install(store).expect("安装配置仓库应成功");

        let gateway = Arc::new(
            Gateway::new(
                Arc::new(galax_lb::LoadBalancerRegistry::new(
                    std::collections::HashMap::new(),
                )),
                galax_model::RuntimeConfig::default(),
                galax_model::TimeoutConfig::default(),
                None,
            )
            .unwrap(),
        );
        let app = ObservabilityApp::new(
            gateway,
            config_store,
            &ObservabilityConfig::default(),
            ObservabilityRuntimeInfo {
                system_info: test_system_info(),
                node_token: "node-token".to_string(),
            },
        );

        let empty_headers = http::HeaderMap::new();
        let unauthorized = app
            .internal_runtime_response(paths::SYSTEM_INFO, None, &empty_headers)
            .await;
        assert_eq!(unauthorized.status(), 401);

        let mut headers = http::HeaderMap::new();
        headers.insert(
            paths::NODE_TOKEN_HEADER,
            http::HeaderValue::from_static("node-token"),
        );
        let info = app
            .internal_runtime_response(paths::SYSTEM_INFO, None, &headers)
            .await;
        assert_eq!(info.status(), 200);
        let info_json: serde_json::Value =
            serde_json::from_slice(info.body()).expect("系统信息应为合法 JSON");
        assert_eq!(info_json["nodeId"], "test-node");

        let metrics = app
            .internal_runtime_response(paths::METRICS, None, &headers)
            .await;
        assert_eq!(metrics.status(), 200);
        let metrics_json: serde_json::Value =
            serde_json::from_slice(metrics.body()).expect("指标应为合法 JSON");
        assert!(metrics_json.get("routesCount").is_some());

        let services = app
            .internal_runtime_response(paths::SERVICES, Some("force_refresh=true"), &headers)
            .await;
        assert_eq!(services.status(), 200);
        let services_json: serde_json::Value =
            serde_json::from_slice(services.body()).expect("服务列表应为合法 JSON");
        assert!(services_json.is_array());

        let tools = app
            .internal_runtime_response(paths::MCP_TOOLS, None, &headers)
            .await;
        assert_eq!(tools.status(), 400);

        let _ = std::fs::remove_file(&path);
    }
}
