//! 控制台插件视图组装与 YAML 参数解析辅助。

use serde::{Deserialize, Serialize};

/// 控制台插件启停与 YAML 配置更新载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: Option<i32>,
}

/// 统一解析插件 YAML 配置文本为可选 `serde_json::Value`。
pub(crate) fn parse_plugin_yaml_args(yaml: &str) -> Result<Option<serde_json::Value>, String> {
    if yaml.trim().is_empty() {
        return Ok(None);
    }
    yaml_serde::from_str::<serde_json::Value>(yaml)
        .map(Some)
        .map_err(|e| format!("YAML 格式解析失败: {e}"))
}

/// 统一组装控制台插件视图列表（供全局插件与路由级插件列表接口共用）。
///
/// `enabled_only` 为 `true` 时仅返回已启用的插件，避免展开行等场景全量构造 30+ 个未启用插件元数据。
pub(crate) fn build_plugin_view_list(
    existing_plugins: &[galax_model::PluginDefinition],
    default_priority: i32,
    custom_category: &str,
    enabled_only: bool,
) -> Vec<serde_json::Value> {
    let metas = galax_plugin_schema::all_plugin_metas();
    let capacity = if enabled_only {
        existing_plugins.len()
    } else {
        metas.len() + existing_plugins.len()
    };
    let mut response_plugins = Vec::with_capacity(capacity);
    let mut covered: Vec<&str> = Vec::with_capacity(existing_plugins.len());

    for p_meta in metas {
        let configured = existing_plugins.iter().find(|p| p.name == p_meta.name);
        let enabled = configured.is_some();
        if enabled_only && !enabled {
            continue;
        }
        let priority = configured.map(|p| p.order).unwrap_or(default_priority);
        let config_yaml = configured
            .and_then(|p| p.args.as_ref())
            .and_then(|args| yaml_serde::to_string(args).ok())
            .unwrap_or_default();
        if enabled {
            covered.push(p_meta.name);
        }

        response_plugins.push(serde_json::json!({
            "name": p_meta.name,
            "title": p_meta.title,
            "description": p_meta.description,
            "category": p_meta.category,
            "builtIn": true,
            "enabled": enabled,
            "priority": priority,
            "configYaml": config_yaml
        }));
    }

    for p in existing_plugins
        .iter()
        .filter(|p| !covered.contains(&p.name.as_str()))
    {
        let config_yaml = p
            .args
            .as_ref()
            .and_then(|args| yaml_serde::to_string(args).ok())
            .unwrap_or_default();
        response_plugins.push(serde_json::json!({
            "name": p.name,
            "title": format!("{} (自定义)", p.name),
            "description": format!("自定义插件(不在内置清单中)，优先级 order 为 {}。", p.order),
            "category": custom_category,
            "builtIn": false,
            "enabled": true,
            "priority": p.order,
            "configYaml": config_yaml
        }));
    }

    response_plugins
}
