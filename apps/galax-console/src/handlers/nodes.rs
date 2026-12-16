use axum::{Json, extract::State, http::HeaderMap};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::common::*;
use galax_common::{NodeHeartbeat, paths::NODE_TOKEN_HEADER};

use crate::admin::{NodeRecord, NodeRegistration};
use crate::service::AppState;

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
    if payload.service_port == 0 || payload.observability_port == 0 {
        return Err(ApiError::bad_request(
            "servicePort 与 observabilityPort 均不能为 0",
        ));
    }
    if payload.version.len() > 64 || payload.metadata.len() > 1024 {
        return Err(ApiError::bad_request("节点心跳字段长度超出限制"));
    }
    // 节点心跳必须显式携带本机可达 IP。
    if payload.ip.trim().is_empty() {
        return Err(ApiError::bad_request("节点心跳必须携带 ip"));
    }
    let node_ip = payload
        .ip
        .trim()
        .parse::<IpAddr>()
        .map_err(|_| ApiError::bad_request("节点上报的 ip 格式非法"))?;
    let service_addr = SocketAddr::new(node_ip, payload.service_port);
    let node_id = service_addr.to_string();
    let derived = SocketAddr::new(node_ip, payload.observability_port);
    let api_url = format!("http://{derived}");
    if api_url.len() > 512 {
        return Err(ApiError::bad_request("推导出的节点运行态地址过长"));
    }
    let registration = NodeRegistration {
        node_id,
        api_url,
        version: payload.version,
        started_at: payload.started_at,
        metadata: payload.metadata,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    state
        .node_store
        .upsert_node_heartbeat(registration, now)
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
        .node_store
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
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let nodes = state
        .node_store
        .list_nodes(now)
        .await
        .map_err(|error| ApiError::internal("查询节点选项失败", error))?;
    let nodes = nodes
        .into_iter()
        .map(|node| NodeOption {
            node_id: node.node_id,
            online: node.online,
        })
        .collect();
    ok_json(NodeOptionsResponse { nodes })
}
