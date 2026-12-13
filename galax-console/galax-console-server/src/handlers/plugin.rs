use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use std::sync::Arc;

use crate::models::PluginConfigPayload;
use crate::service::AppState;

pub async fn get_global_plugins(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<serde_json::Value>> {
    let configured_plugins = state
        .global_plugin_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取全局插件配置失败", e))?;
    ok_json(build_plugin_view_list(&configured_plugins, -100, "auth"))
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> ApiResult<()> {
    let app = state.global_plugin_app();
    if payload.enabled {
        let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
        app.upsert(galax_model::PluginDefinition {
            name: plugin_name,
            args,
            order: payload.priority.unwrap_or(0),
        })
        .await?;
    } else {
        app.delete(&plugin_name).await?;
    }
    ok_json(())
}
