//! 节点内部运行态只读接口（供独立控制台查询网关节点运行态）。

use std::sync::{Arc, OnceLock};

use http::Response;

use crate::observability::json_response;
use crate::runtime_view::LocalRuntimeView;
use galax_common::{SystemInfo, constant_time_token_eq, paths};
use galax_config::ConfigViewHandle;
use galax_core::Gateway;
use galax_model::SecretString;

/// 节点内部运行态接口实现：持有本地运行态视图并在配置仓库就绪后惰性初始化。
pub(crate) struct NodeRuntimeApi {
    runtime: Arc<Gateway>,
    config_view: ConfigViewHandle,
    system_info: SystemInfo,
    node_token: SecretString,
    local_view: OnceLock<Arc<LocalRuntimeView>>,
}

impl NodeRuntimeApi {
    pub(crate) fn new(
        runtime: Arc<Gateway>,
        config_view: ConfigViewHandle,
        system_info: SystemInfo,
        node_token: SecretString,
    ) -> Self {
        Self {
            runtime,
            config_view,
            system_info,
            node_token,
            local_view: OnceLock::new(),
        }
    }

    fn local_view(&self) -> Option<Arc<LocalRuntimeView>> {
        if let Some(view) = self.local_view.get() {
            return Some(view.clone());
        }
        let config_view = self.config_view.current()?;
        let view = Arc::new(LocalRuntimeView::new(
            self.runtime.clone(),
            config_view,
            Arc::new(self.system_info.clone()),
        ));
        let _ = self.local_view.set(view);
        self.local_view.get().cloned()
    }

    pub(crate) fn authorize_node(&self, headers: &http::HeaderMap) -> bool {
        headers
            .get(paths::NODE_TOKEN_HEADER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| constant_time_token_eq(value, self.node_token.expose_secret()))
    }

    pub(crate) async fn response(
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
            paths::SYSTEM_INFO => runtime_json(view.system_info().await),
            paths::METRICS => runtime_json(view.metrics().await),
            paths::SERVICE_NAMES => runtime_json(view.service_names().await),
            paths::DISCOVERY_ACTIVE => runtime_json(
                view.discovery_active_ids()
                    .await
                    .map(|ids| ids.into_iter().collect::<Vec<_>>()),
            ),
            paths::MCP_RUNTIME => runtime_json(view.mcp_runtime_statuses().await),
            paths::CONFIG_APPLY_STATUS => runtime_json(view.config_apply_status().await),
            paths::SERVICES => {
                let params = parse_query(query);
                let keyword = params.get("keyword").map(String::as_str);
                let force_refresh = params
                    .get("force_refresh")
                    .is_some_and(|value| matches!(value.as_str(), "true" | "1"));
                runtime_json(view.services(keyword, force_refresh).await)
            }
            paths::MCP_TOOLS => {
                let params = parse_query(query);
                let Some(service_id) = params.get("id") else {
                    return json_error_response(400, "缺少查询参数 id");
                };
                runtime_json(view.mcp_tools(service_id).await)
            }
            _ => json_error_response(404, "节点内部接口不存在"),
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
    use galax_common::PortInfo;
    use galax_config::{CachedConfigStore, ConfigView, FileConfigStore};
    use galax_core::Gateway;
    use galax_model::{RuntimeConfig, TimeoutConfig};

    fn test_system_info() -> SystemInfo {
        SystemInfo {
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
        }
    }

    #[tokio::test]
    async fn internal_runtime_endpoints_require_token_and_return_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "galax_observability_test_{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let backend = Arc::new(FileConfigStore::new(&path).expect("文件配置源应创建成功"));
        let source = backend.change_source();
        let store: Arc<dyn ConfigView> = CachedConfigStore::new(backend, Arc::new(source))
            .await
            .expect("缓存配置源应创建成功");
        let config_view = ConfigViewHandle::default();
        config_view
            .install(store.clone())
            .expect("安装配置仓库应成功");

        let gateway = Arc::new(
            Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).unwrap(),
        );
        let api = NodeRuntimeApi::new(
            gateway,
            config_view,
            test_system_info(),
            "node-token".to_string().into(),
        );

        let empty_headers = http::HeaderMap::new();
        let unauthorized = api.response(paths::SYSTEM_INFO, None, &empty_headers).await;
        assert_eq!(unauthorized.status(), 401);

        let mut headers = http::HeaderMap::new();
        headers.insert(
            paths::NODE_TOKEN_HEADER,
            http::HeaderValue::from_static("node-token"),
        );
        let info = api.response(paths::SYSTEM_INFO, None, &headers).await;
        assert_eq!(info.status(), 200);
        let info_json: serde_json::Value =
            serde_json::from_slice(info.body()).expect("系统信息应为合法 JSON");
        assert_eq!(info_json["version"], "0.7.0-test");

        let metrics = api.response(paths::METRICS, None, &headers).await;
        assert_eq!(metrics.status(), 200);
        let metrics_json: serde_json::Value =
            serde_json::from_slice(metrics.body()).expect("指标应为合法 JSON");
        assert!(metrics_json.get("routesCount").is_some());

        let config_status = api
            .response(paths::CONFIG_APPLY_STATUS, None, &headers)
            .await;
        assert_eq!(config_status.status(), 200);
        let config_status_json: serde_json::Value =
            serde_json::from_slice(config_status.body()).expect("配置生效状态应为合法 JSON");
        assert_eq!(config_status_json["state"], "starting");
        assert_eq!(config_status_json["activeGeneration"], 1);
        assert_eq!(
            config_status_json["desiredRevision"],
            store.current_local_revision()
        );
        assert!(
            config_status_json.get("lastSuccessGeneration").is_none(),
            "首次成功发布前不得伪造最近成功代际"
        );

        let services = api
            .response(paths::SERVICES, Some("force_refresh=true"), &headers)
            .await;
        assert_eq!(services.status(), 200);
        let services_json: serde_json::Value =
            serde_json::from_slice(services.body()).expect("服务列表应为合法 JSON");
        assert!(services_json.is_array());

        let tools = api.response(paths::MCP_TOOLS, None, &headers).await;
        assert_eq!(tools.status(), 400);

        let _ = std::fs::remove_file(&path);
    }
}
