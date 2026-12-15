use axum::{Json, extract::State, http::HeaderMap};
use serde::Serialize;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::common::*;
use crate::admin::{NodeHeartbeat, NodeRecord};
use crate::runtime::paths::NODE_TOKEN_HEADER;
use crate::service::{AppState, ConsoleMode};

/// 节点注册心跳上报（内部节点接口，使用共享节点令牌鉴权）。
pub async fn node_heartbeat_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<NodeHeartbeat>,
) -> ApiResult<()> {
    let provided = headers
        .get(NODE_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if state.node_token.is_empty() || provided != state.node_token {
        return Err(ApiError::unauthorized("节点心跳鉴权失败"));
    }
    if payload.node_id.trim().is_empty() || payload.api_url.trim().is_empty() {
        return Err(ApiError::bad_request("node_id 与 api_url 不能为空"));
    }
    let api_url = payload.api_url.trim();
    if !api_url.starts_with("http://") && !api_url.starts_with("https://") {
        return Err(ApiError::bad_request(
            "api_url 必须以 http:// 或 https:// 开头",
        ));
    }
    if payload.node_id.len() > 128
        || payload.api_url.len() > 512
        || payload.name.len() > 128
        || payload.version.len() > 64
        || payload.metadata.len() > 1024
    {
        return Err(ApiError::bad_request("节点心跳字段长度超出限制"));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    state
        .admin_store
        .upsert_node_heartbeat(payload, now)
        .await
        .map_err(|error| ApiError::internal("保存节点心跳失败", error))?;
    ok_json(())
}

/// 查询已注册节点及其在线状态（仅管理员）。
pub async fn list_nodes_handler(State(state): State<Arc<AppState>>) -> ApiResult<Vec<NodeRecord>> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let nodes = state
        .admin_store
        .list_nodes(now)
        .await
        .map_err(|error| ApiError::internal("查询节点注册表失败", error))?;
    ok_json(nodes)
}

/// 节点选择器选项（登录用户可用，仅暴露节点标识、名称与在线状态）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOption {
    pub node_id: String,
    pub name: String,
    pub online: bool,
}

/// 节点选择器选项响应（附带运行模式，嵌入式模式下前端隐藏选择器）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOptionsResponse {
    pub mode: ConsoleMode,
    pub nodes: Vec<NodeOption>,
}

/// 查询节点选择器选项与运行模式（任意已认证用户可用）。
pub async fn list_node_options_handler(
    State(state): State<Arc<AppState>>,
) -> ApiResult<NodeOptionsResponse> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let nodes = state
        .admin_store
        .list_nodes(now)
        .await
        .map_err(|error| ApiError::internal("查询节点选项失败", error))?;
    let nodes = nodes
        .into_iter()
        .map(|node| NodeOption {
            node_id: node.node_id,
            name: if node.name.is_empty() {
                "未命名节点".to_string()
            } else {
                node.name
            },
            online: node.online,
        })
        .collect();
    ok_json(NodeOptionsResponse {
        mode: state.console_mode,
        nodes,
    })
}
