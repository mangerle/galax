use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, Query, State},
};
use std::sync::Arc;

use crate::application::DiscoverySourceSummary;
use crate::service::AppState;
use galax_model::DiscoveryConfig;

/// 获取服务发现源列表,附带运行期是否已在 Composite 生效的状态。
pub async fn list_discovery_sources(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Vec<DiscoverySourceSummary>> {
    let sources = state
        .discovery_app()
        .list(&query.selector())
        .await
        .map_err(|e| ApiError::internal("读取服务发现源配置失败", e))?;
    ok_json(sources)
}

/// 快速切换服务发现源的启用/停用状态。
#[derive(serde::Deserialize)]
pub struct ToggleSourcePayload {
    pub enabled: bool,
}

pub async fn toggle_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(payload): Json<ToggleSourcePayload>,
) -> ApiResult<()> {
    state
        .discovery_app()
        .toggle(&source_id, payload.enabled)
        .await?;
    ok_json(())
}

/// 新建服务发现源（201 Created），重复 ID 返回 409 Conflict。
pub async fn create_discovery_source(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DiscoveryConfig>,
) -> ApiCreated<()> {
    state.discovery_app().create(payload).await?;
    created_json(())
}

/// 更新服务发现源，允许通过 payload.id 改名。
pub async fn update_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(payload): Json<DiscoveryConfig>,
) -> ApiResult<()> {
    state.discovery_app().update(&source_id, payload).await?;
    ok_json(())
}

/// 删除服务发现源。
pub async fn delete_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
) -> ApiResult<()> {
    state.discovery_app().delete(&source_id).await?;
    ok_json(())
}
