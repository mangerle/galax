use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::PluginConfigPayload;
use crate::service::{ApiResponse, AppState};

pub async fn get_global_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let dynamic_config = load_config_or_err!(state);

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

        if let Some(global_p) = dynamic_config
            .global_plugins
            .iter()
            .find(|gp| gp.name == name)
        {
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
    for global_p in &dynamic_config.global_plugins {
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
    // enabled=true -> upsert(新增或整体替换);enabled=false -> 删除(幂等)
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
        // 保存前预检:配置无法构建(未知插件名/缺失必填字段等)当场 400 报具体原因,
        // 避免「保存成功但运行期构建失败静默跳过」的隐蔽失败(如 CanarySplit 缺 meta_value)。
        if let Err(e) = galax_plugin::factory::validate_plugin(&plugin_def) {
            return bad_request(format!("插件配置无效: {e:#}"));
        }
        let name_for_modify = plugin_name.clone();
        state
            .config_store
            .modify_all(Box::new(move |config| {
                if let Some(pos) = config
                    .global_plugins
                    .iter()
                    .position(|p| p.name == name_for_modify)
                {
                    config.global_plugins[pos] = plugin_def;
                } else {
                    config.global_plugins.push(plugin_def);
                }
                Ok(())
            }))
            .await
    } else {
        let name_for_modify = plugin_name.clone();
        state
            .config_store
            .modify_all(Box::new(move |config| {
                config.global_plugins.retain(|p| p.name != name_for_modify);
                Ok(())
            }))
            .await
    };

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!(
                "成功更新全局插件 [{}] 状态，enabled={}",
                plugin_name,
                payload.enabled
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
