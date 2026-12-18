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
