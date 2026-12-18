//! 控制台 handler 共享项: 按职责拆分为错误映射（[`error`]）、插件视图（[`plugin_view`]）与审计辅助（[`audit`]）。

mod audit;
mod error;
mod json;
mod plugin_policy;
mod plugin_view;

use std::time::Duration;

use galax_common::NodeSelector;

pub(crate) use audit::audit_action_for_mutation;
pub(crate) use error::{
    ApiCreated, ApiError, ApiResult, created_json, error_response, ok_json, unauthorized,
};
pub(crate) use json::ApiJson;
pub(crate) use plugin_policy::{
    ensure_admin, ensure_plugin_mutation_allowed, ensure_route_plugins_allowed,
};
pub(crate) use plugin_view::{PluginConfigPayload, build_plugin_view_list, parse_plugin_yaml_args};

/// 将运行态节点查询错误映射为明确 HTTP 状态码（节点离线/无节点 503，节点不存在 404）。
pub(crate) fn map_runtime_error(context: &'static str, error: anyhow::Error) -> ApiError {
    if let Some(node_error) = error.downcast_ref::<crate::runtime::RuntimeNodeError>() {
        return match node_error {
            crate::runtime::RuntimeNodeError::NoOnlineNode => {
                ApiError::service_unavailable("当前没有在线的网关节点，请稍后重试")
            }
            crate::runtime::RuntimeNodeError::NodeNotFound(node_id) => {
                ApiError::not_found(format!("网关节点 [{node_id}] 不存在"))
            }
            crate::runtime::RuntimeNodeError::NodeOffline(node_id) => {
                ApiError::service_unavailable(format!("网关节点 [{node_id}] 当前离线"))
            }
        };
    }
    ApiError::internal(context, error)
}

/// 当前登录用户,由认证中间件解析后注入到请求扩展中供下游 handler 使用。
#[derive(Clone)]
pub struct CurrentUser {
    pub username: String,
    pub role: crate::models::UserRole,
}

/// 会话有效期: 勾选"自动登录"为 7 天, 否则为 1 小时。
pub(crate) fn session_ttl(remember: bool) -> Duration {
    if remember {
        Duration::from_secs(7 * 24 * 60 * 60)
    } else {
        Duration::from_secs(60 * 60)
    }
}

/// 运行态查询节点选择参数（`node_id` 缺省为最近在线节点，`cluster` 为集群聚合）。
#[derive(Debug, Default, serde::Deserialize)]
pub struct NodeSelectionQuery {
    pub node_id: Option<String>,
}

impl NodeSelectionQuery {
    pub(crate) fn selector(&self) -> NodeSelector {
        NodeSelector::parse(self.node_id.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;
    use http::StatusCode;

    use super::*;
    use crate::runtime::RuntimeNodeError;

    #[test]
    fn runtime_node_errors_map_to_clear_http_statuses() {
        let unavailable = map_runtime_error(
            "测试查询",
            anyhow::Error::new(RuntimeNodeError::NoOnlineNode),
        )
        .into_response();
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);

        let offline = map_runtime_error(
            "测试查询",
            anyhow::Error::new(RuntimeNodeError::NodeOffline("node-a".to_string())),
        )
        .into_response();
        assert_eq!(offline.status(), StatusCode::SERVICE_UNAVAILABLE);

        let missing = map_runtime_error(
            "测试查询",
            anyhow::Error::new(RuntimeNodeError::NodeNotFound("node-b".to_string())),
        )
        .into_response();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let backend = map_runtime_error("测试查询", anyhow::anyhow!("底层故障")).into_response();
        assert_eq!(backend.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
