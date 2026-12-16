use axum::{Json, extract::State, http::HeaderMap};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;

use super::common::*;
use galax_common::{NodeHeartbeat, paths::NODE_TOKEN_HEADER};

use crate::application::NodeRecord;
use crate::server::AppState;

/// 基于 SHA-256 定长摘要的恒定时间令牌比较，避免共享节点令牌存在长度与时序侧信道。
fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let lhs = Sha256::digest(provided.as_bytes());
    let rhs = Sha256::digest(expected.as_bytes());
    let mut diff = 0u8;
    for (a, b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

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
    if !constant_time_token_eq(provided, &state.node_token) {
        return Err(ApiError::unauthorized("节点心跳鉴权失败"));
    }
    state.node_app().record_heartbeat(payload).await?;
    ok_json(())
}

/// 查询已注册节点及其在线状态（仅管理员）。
pub async fn list_nodes_handler(State(state): State<Arc<AppState>>) -> ApiResult<Vec<NodeRecord>> {
    let nodes = state.node_app().list_nodes().await?;
    ok_json(nodes)
}

/// 节点选择器选项（登录用户可用，仅暴露节点标识、名称与在线状态）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOption {
    pub node_id: String,
    pub online: bool,
}

/// 节点选择器选项响应。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOptionsResponse {
    pub nodes: Vec<NodeOption>,
}

/// 查询节点选择器选项与运行模式（任意已认证用户可用）。
pub async fn list_node_options_handler(
    State(state): State<Arc<AppState>>,
) -> ApiResult<NodeOptionsResponse> {
    let nodes = state.node_app().list_nodes().await?;
    let nodes = nodes
        .into_iter()
        .map(|node| NodeOption {
            node_id: node.node_id,
            online: node.online,
        })
        .collect();
    ok_json(NodeOptionsResponse { nodes })
}
