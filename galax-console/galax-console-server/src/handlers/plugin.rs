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

    // 内置的可用插件模板，从 galax-plugin 单一事实来源共享元数据生成
    let built_in_templates: Vec<serde_json::Value> = all_plugin_metas()
        .iter()
        .map(|p_meta| {
            serde_json::json!({
                "name": p_meta.name,
                "title": p_meta.title,
                "description": p_meta.description,
                "category": p_meta.category,
                "builtIn": true
            })
        })
        .collect();

    let mut response_plugins = Vec::new();

    // 1. 处理所有内置插件模板
    for mut p in built_in_templates {
        let name = p
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or_default()
            .to_string();
        let mut enabled = false;
        let mut priority = -100;
        let mut config_yaml = "".to_string();

        if let Some(global_p) = configured_plugins.iter().find(|gp| gp.name == name) {
            enabled = true;
            priority = global_p.order;
            if let Some(ref args) = global_p.args {
                if let Ok(y_str) = serde_yaml::to_string(args) {
                    config_yaml = y_str;
                }
            }
        }

        if let Some(obj) = p.as_object_mut() {
            obj.insert("enabled".to_string(), serde_json::Value::Bool(enabled));
            obj.insert(
                "priority".to_string(),
                serde_json::Value::Number(priority.into()),
            );
            obj.insert(
                "configYaml".to_string(),
                serde_json::Value::String(config_yaml),
            );
        }
        response_plugins.push(p);
    }

    // 2. 动态搜集并追加那些「在配置文件中配置了，但不在上述内置列表中」的自定义插件
    for global_p in &configured_plugins {
        let name_exists = response_plugins
            .iter()
            .any(|p| p.get("name").and_then(|n| n.as_str()) == Some(&global_p.name));

        if !name_exists {
            let mut config_yaml = "".to_string();
            if let Some(ref args) = global_p.args {
                if let Ok(y_str) = serde_yaml::to_string(args) {
                    config_yaml = y_str;
                }
            }

            let custom_plugin = serde_json::json!({
                "name": global_p.name,
                "title": format!("{} (自定义)", global_p.name),
                "description": format!("从动态配置文件中加载的自定义插件，优先级 order 为 {}。", global_p.order),
                "category": "auth",
                "builtIn": false,
                "enabled": true,
                "priority": global_p.order,
                "configYaml": config_yaml
            });
            response_plugins.push(custom_plugin);
        }
    }

    Json(ApiResponse::success(response_plugins)).into_response()
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> impl IntoResponse {
    let app = GlobalPluginApplication::new(state.config_store.clone());
    let result = if payload.enabled {
        let args = if payload.config_yaml.trim().is_empty() {
            None
        } else {
            match serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml) {
                Ok(v) => Some(v),
                Err(e) => {
                    return bad_request(format!("YAML 格式解析失败: {}", e));
                }
            }
        };

        let plugin_def = galax_router::PluginDefinition {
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
