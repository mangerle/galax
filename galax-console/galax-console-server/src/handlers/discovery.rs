use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::DiscoveryApplication;
use crate::service::{ApiResponse, AppState};
use galax_model::DiscoveryConfig;

/// 获取服务发现源列表,附带运行期是否已在 Composite 生效的状态。
pub async fn list_discovery_sources(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = DiscoveryApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.list().await {
        Ok(items) => (StatusCode::OK, Json(ApiResponse::success(items))).into_response(),
        Err(error) => {
            log::error!("读取服务发现源配置失败: {:?}", error);
            internal_server_error("读取服务发现源配置失败")
        }
    }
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
) -> impl IntoResponse {
    let app = DiscoveryApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.toggle(&source_id, payload.enabled).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

pub async fn create_discovery_source(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DiscoveryConfig>,
) -> impl IntoResponse {
    let app = DiscoveryApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.create(payload).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 更新服务发现源，允许通过 payload.id 改名。
pub async fn update_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(payload): Json<DiscoveryConfig>,
) -> impl IntoResponse {
    let app = DiscoveryApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.update(&source_id, payload).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 删除服务发现源。
pub async fn delete_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = DiscoveryApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.delete(&source_id).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}
