use axum::extract::{Query, State};
use serde::Serialize;
use std::sync::Arc;

use super::common::*;
use crate::server::AppState;
use galax_common::{NodeConfigApplyStatus, SystemMetrics};

/// 运行监控指标接口（节点运行态通过 HTTP 客户端查询并做短时缓存）。
pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Arc<SystemMetrics>> {
    let collected = state
        .runtime_client()
        .metrics(&query.selector())
        .await
        .map_err(|error| ApiError::internal("采集运行监控指标失败", error))?;
    ok_json(Arc::new(collected))
}

/// 节点动态配置生效状态聚合报告。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigStatusReport {
    /// 控制台配置仓库当前修订号（仅供参考，节点最终以自身期望/生效修订为准）。
    pub config_revision: u64,
    /// 目标节点生效状态列表。
    pub nodes: Vec<NodeConfigApplyStatus>,
}

/// 查询目标节点动态配置生效状态（已认证用户可用，供全局状态横幅与系统页展示）。
pub async fn config_status_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<ConfigStatusReport> {
    let nodes = state
        .runtime_client()
        .config_apply_status(&query.selector())
        .await
        .map_err(|error| ApiError::internal("查询节点配置生效状态失败", error))?;
    let config_revision = state.config_view.current_local_revision();
    ok_json(ConfigStatusReport {
        config_revision,
        nodes,
    })
}
