use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use galax_config::StoreError;
use galax_model::PluginDefinition;
use std::sync::Arc;

use crate::application::vec_store;
use crate::service::AppState;

pub async fn get_global_plugins(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<serde_json::Value>> {
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取全局插件配置失败", e))?;
    ok_json(build_plugin_view_list(
        &config.global_plugins,
        -100,
        "auth",
        false,
    ))
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> ApiResult<()> {
    if payload.enabled {
        let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
        let plugin = PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        };
        galax_plugin::factory::validate_plugin(&plugin)
            .map_err(|error| StoreError::Validation(format!("插件配置无效: {error:#}")))?;
        vec_store(&state.config_store, |c| &mut c.global_plugins, |p| &p.name)
            .upsert(plugin)
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=true", plugin_name);
    } else {
        vec_store(&state.config_store, |c| &mut c.global_plugins, |p| &p.name)
            .delete_idempotent(&plugin_name)
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=false", plugin_name);
    }
    ok_json(())
}
