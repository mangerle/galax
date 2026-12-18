use super::common::*;
use axum::{
    Json,
    extract::{Extension, Path as AxumPath, State},
};
use galax_model::PluginDefinition;
use std::sync::Arc;

use crate::server::AppState;

pub async fn get_global_plugins(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<serde_json::Value>> {
    let plugins = state
        .plugin_app()
        .list_global()
        .await
        .map_err(|e| ApiError::internal("读取全局插件配置失败", e))?;
    ok_json(build_plugin_view_list(&plugins, -100, "auth", false))
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> ApiResult<()> {
    ensure_admin(&current, "全局插件配置仅管理员可修改")?;
    let plugin = if payload.enabled {
        let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
        Some(PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        })
    } else {
        None
    };
    state
        .plugin_app()
        .update_global(&plugin_name, plugin)
        .await?;
    ok_json(())
}
