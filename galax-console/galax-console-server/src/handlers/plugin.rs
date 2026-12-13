use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::GlobalPluginApplication;
use crate::models::PluginConfigPayload;
use crate::service::{ApiResponse, AppState};

pub async fn get_global_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = GlobalPluginApplication::new(state.config_store.clone());
    let configured_plugins = match app.list().await {
        Ok(plugins) => plugins,
        Err(error) => {
            log::error!("读取全局插件配置失败: {:?}", error);
            return internal_server_error("读取全局插件配置失败");
        }
    };

    let response_plugins = build_plugin_view_list(&configured_plugins, -100, "auth");
    Json(ApiResponse::success(response_plugins)).into_response()
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> impl IntoResponse {
    let app = GlobalPluginApplication::new(state.config_store.clone());
    let result = if payload.enabled {
        let args = match parse_plugin_yaml_args(&payload.config_yaml) {
            Ok(v) => v,
            Err(msg) => return bad_request(msg),
        };

        let plugin_def = galax_model::PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        };
        app.upsert(plugin_def).await
    } else {
        app.delete(&plugin_name).await
    };

    match result {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}
