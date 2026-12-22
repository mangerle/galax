//! 内置插件的配置结构体、展示元数据与纯配置校验契约层。
//!
//! 本 crate 不依赖 Pingora 或数据面运行时：网关插件实现与管理端都依赖它，
//! 通过 `inventory` 在编译期自动注册每个内置插件的元数据与校验入口，
//! 新增插件只需增加插件 schema 模块并提交 [`PluginSchema`]，无需维护中央校验分发表。

use std::str::FromStr;
use std::sync::OnceLock;

use http::header::HeaderName;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

pub mod adaptive_concurrency;
pub mod api_key;
pub mod api_signature;
pub mod basic_auth;
pub mod body_size_limit;
pub mod canary_split;
pub mod circuit_breaker;
pub mod compression;
pub mod concurrency_limit;
pub mod cors;
pub mod debug_headers;
pub mod ext_authz;
pub mod fault_injection;
pub mod grpc;
pub mod header;
pub mod ip_pattern;
pub mod ip_restriction;
pub mod jwt;
pub mod mock;
pub mod oidc_auth;
pub mod rate_limit;
pub mod redirect;
pub mod request_decompression;
pub mod request_id;
pub mod request_transform;
pub mod request_validator;
pub mod response_cache;
pub mod response_transform;
pub mod rule_expr;
pub mod time_based_access;
pub mod traffic_mirror;
pub mod traffic_routing;
pub mod transform_ops;
pub mod waf;
pub mod waf_builtin;

/// serde 默认值辅助：布尔字段缺省为 true。
pub fn default_true() -> bool {
    true
}

/// 内置插件静态展示元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginMeta {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

impl PluginMeta {
    /// 是否属于认证/安全敏感插件。
    ///
    /// 设计原理：`auth`（JWT、ApiKey、BasicAuth、ApiSignature）与 `security`
    /// （WAF、IP 限制、CORS、请求校验、时间访问控制等）插件直接决定数据面认证与
    /// 访问控制边界。管理端据此实施最小权限约束：普通用户不得新增、修改或禁用
    /// 敏感插件，避免通过关闭鉴权插件绕过认证。
    pub fn is_security_sensitive(&self) -> bool {
        matches!(self.category, "auth" | "security")
    }
}

/// 单个内置插件的 schema 注册描述符：展示元数据 + 从 JSON 参数执行的纯配置校验入口。
#[derive(Clone, Copy)]
pub struct PluginSchema {
    pub meta: PluginMeta,
    pub validate: fn(Option<&Value>) -> anyhow::Result<()>,
}

inventory::collect!(PluginSchema);

/// 插件配置校验错误。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum PluginValidationError {
    /// 配置引用了未注册插件（对应管理端 400 校验失败）。
    #[error("未知插件 [name={plugin}]，请检查插件名拼写")]
    UnknownPlugin { plugin: String },
    /// 插件配置解析或语义校验失败。
    #[error("插件 [{plugin}] 配置校验失败: {message}")]
    InvalidConfig { plugin: String, message: String },
}

/// 按插件通用的零克隆方式反序列化 JSON 配置：`None` 或 `Null` 按空对象 `{}` 解析。
///
/// # Errors
/// JSON 结构不符合插件配置 Schema 时返回中文错误。
pub fn parse_plugin_config<T: DeserializeOwned>(args: Option<&Value>) -> anyhow::Result<T> {
    let parsed = match args {
        Some(Value::Null) | None => serde_json::from_value(Value::Object(serde_json::Map::new())),
        Some(value) => T::deserialize(value),
    };
    parsed.map_err(|error| anyhow::anyhow!("插件配置解析失败: {error}"))
}

/// 统一校验并解析 HTTP 请求/响应头名。
///
/// 收敛管理端配置预检与数据面构建期的头名解析口径，确保错误文案与校验规则一致。
///
/// # Errors
/// Header 名称非法时返回包含原始值与解析原因的中文错误。
pub fn parse_header_name(raw: &str, label: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_str(raw).map_err(|error| anyhow::anyhow!("无效的{label} [{}]: {}", raw, error))
}

/// 返回全部通过 inventory 注册的插件 schema（按插件名排序）。
pub fn all_plugin_schemas() -> &'static [PluginSchema] {
    static SCHEMAS: OnceLock<Vec<PluginSchema>> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let mut schemas: Vec<PluginSchema> = inventory::iter::<PluginSchema>().copied().collect();
        schemas.sort_by_key(|schema| schema.meta.name);
        schemas
    })
}

/// 返回全部内置插件展示元数据（按插件名排序，首次访问后缓存复用）。
pub fn all_plugin_metas() -> &'static [PluginMeta] {
    static METAS: OnceLock<Vec<PluginMeta>> = OnceLock::new();
    METAS.get_or_init(|| {
        all_plugin_schemas()
            .iter()
            .map(|schema| schema.meta)
            .collect()
    })
}

/// 校验一组插件定义（全局插件、路由插件或 MCP 全局插件）。
///
/// # Errors
/// 任一插件未注册或其配置未通过对应 schema 校验时返回 [`PluginValidationError`]。
pub fn validate_plugin_definitions(
    plugins: &[galax_model::PluginDefinition],
) -> Result<(), PluginValidationError> {
    for plugin in plugins {
        validate_plugin_config(&plugin.name, plugin.args.as_ref())?;
    }
    Ok(())
}

/// 按插件名在预排序缓存中二分查找 schema 注册项。
pub fn find_plugin_schema(name: &str) -> Option<&'static PluginSchema> {
    let schemas = all_plugin_schemas();
    schemas
        .binary_search_by_key(&name, |schema| schema.meta.name)
        .ok()
        .map(|idx| &schemas[idx])
}

/// 校验指定插件名称的配置参数；管理端与插件工厂共用该入口。
///
/// # Errors
/// 未知插件返回 [`PluginValidationError::UnknownPlugin`]；
/// 参数反序列化或语义校验失败返回 [`PluginValidationError::InvalidConfig`]。
pub fn validate_plugin_config(
    plugin_name: &str,
    args: Option<&Value>,
) -> Result<(), PluginValidationError> {
    let Some(schema) = find_plugin_schema(plugin_name) else {
        return Err(PluginValidationError::UnknownPlugin {
            plugin: plugin_name.to_string(),
        });
    };
    (schema.validate)(args).map_err(|error| PluginValidationError::InvalidConfig {
        plugin: plugin_name.to_string(),
        message: format!("{error:#}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_collects_all_builtin_plugin_schemas_with_metadata() {
        let schemas = all_plugin_schemas();
        assert!(!schemas.is_empty(), "至少应注册一个内置插件 schema");
        assert!(
            schemas
                .windows(2)
                .all(|window| window[0].meta.name < window[1].meta.name),
            "插件 schema 应按名称严格排序且无重复"
        );
        for schema in schemas {
            assert!(!schema.meta.title.is_empty());
            assert!(!schema.meta.description.is_empty());
            assert!(!schema.meta.category.is_empty());
        }
    }

    #[test]
    fn validation_registry_dispatches_by_plugin_name() {
        assert!(matches!(
            validate_plugin_config("MissingPlugin", None),
            Err(PluginValidationError::UnknownPlugin { .. })
        ));
        assert!(matches!(
            validate_plugin_config("ApiKey", Some(&json!({}))),
            Err(PluginValidationError::InvalidConfig { .. })
        ));
        assert!(
            validate_plugin_config(
                "ApiKey",
                Some(&json!({"keys": [{"key": "k", "client_id": "c"}]}))
            )
            .is_ok()
        );
    }

    #[test]
    fn mock_validation_rejects_invalid_headers_and_content_type() {
        assert!(
            validate_plugin_config(
                "Mock",
                Some(&json!({"body": "ok", "headers": {"bad header": "v"}}))
            )
            .is_err(),
            "非法响应头名称必须在配置预检阶段拒绝"
        );
        assert!(
            validate_plugin_config(
                "Mock",
                Some(&json!({"body": "ok", "headers": {"X-Test": "bad\nvalue"}}))
            )
            .is_err(),
            "含换行的响应头值必须在配置预检阶段拒绝"
        );
        assert!(
            validate_plugin_config(
                "Mock",
                Some(&json!({"body": "ok", "content_type": "bad\nvalue"}))
            )
            .is_err(),
            "非法 content_type 必须在配置预检阶段拒绝"
        );
        assert!(
            validate_plugin_config(
                "Mock",
                Some(&json!({"status": 200, "body": "ok", "headers": {"X-Test": "1"}}))
            )
            .is_ok()
        );
    }

    #[test]
    fn api_signature_validation_rejects_invalid_semantics() {
        for invalid in [
            json!({"app_secrets": {}}),
            json!({"app_secrets": {"": "secret"}}),
            json!({"app_secrets": {"app": " "}}),
            json!({"app_secrets": {"app": "secret"}, "clock_skew_seconds": 0}),
            json!({"app_secrets": {"app": "secret"}, "max_body_buffer_bytes": 0}),
        ] {
            assert!(
                validate_plugin_config("ApiSignature", Some(&invalid)).is_err(),
                "非法 ApiSignature 配置应被拒绝: {invalid}"
            );
        }
        assert!(
            validate_plugin_config(
                "ApiSignature",
                Some(&json!({
                    "app_secrets": {"app": "secret"},
                    "clock_skew_seconds": 300,
                    "max_body_buffer_bytes": 1024
                }))
            )
            .is_ok()
        );
    }

    #[test]
    fn cors_validation_rejects_invalid_header_values() {
        let invalid = json!({
            "allow_origins": ["https://example.com"],
            "allow_methods": ["GET\r\nX-Injected: 1"],
            "allow_headers": ["Content-Type"]
        });
        assert!(
            validate_plugin_config("Cors", Some(&invalid)).is_err(),
            "非法 allow_methods 头值必须在配置预检阶段拒绝"
        );
        let valid = json!({
            "allow_origins": ["https://example.com"],
            "allow_methods": ["GET", "POST", "OPTIONS"],
            "allow_headers": ["Content-Type", "Authorization"]
        });
        assert!(validate_plugin_config("Cors", Some(&valid)).is_ok());
    }
}

#[cfg(test)]
mod schema_range_validation_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_schema_rejects_runtime_silently_clamped_values() {
        let cases = [
            ("ResponseCache", json!({ "max_memory_bytes": 0 })),
            (
                "TrafficRouting",
                json!({ "rules": [{ "target_tag": "gray", "percentage": 101 }] }),
            ),
            (
                "TrafficRouting",
                json!({ "rules": [{ "target_tag": "gray", "headers": { "Bad Header": { "match": "exact", "value": "x" } } }] }),
            ),
            (
                "AdaptiveConcurrency",
                json!({ "sample_window_requests": 0 }),
            ),
            (
                "AdaptiveConcurrency",
                json!({ "initial_concurrency": 2000, "max_concurrency": 1000 }),
            ),
            ("Compression", json!({ "level": 7 })),
            (
                "TrafficMirror",
                json!({ "target": "http://shadow:8080", "timeout_secs": 0 }),
            ),
        ];
        for (plugin, args) in cases {
            assert!(
                validate_plugin_config(plugin, Some(&args)).is_err(),
                "插件 [{plugin}] 非法参数 [{args}] 必须在 schema 校验阶段拒绝"
            );
        }
    }

    #[test]
    fn plugin_form_default_payloads_pass_schema_validation() {
        let defaults = [
            (
                "TimeBasedAccess",
                json!({
                    "policy": "allow",
                    "timezone": "Asia/Shanghai",
                    "rules": [{
                        "type": "weekly",
                        "days_of_week": [1, 2, 3, 4, 5],
                        "start_time": "09:00",
                        "end_time": "18:00"
                    }],
                    "reject_status": 403,
                    "reject_message": "Access denied by time-based access policy"
                }),
            ),
            (
                "RequestTransform",
                json!({
                    "max_body_size": 2097152,
                    "operations": [{
                        "action": "set",
                        "path": "$.metadata.gateway",
                        "value": "Galax"
                    }]
                }),
            ),
            (
                "Compression",
                json!({
                    "algorithms": ["Brotli", "Zstd", "Gzip"],
                    "min_length": 1024,
                    "level": 4,
                    "content_types": ["text/", "application/json"]
                }),
            ),
            (
                "TrafficRouting",
                json!({
                    "meta_key": "lane",
                    "inject_headers": true,
                    "auto_fallback": true
                }),
            ),
        ];
        for (plugin, args) in defaults {
            assert!(
                validate_plugin_config(plugin, Some(&args)).is_ok(),
                "插件表单默认载荷 [{plugin}] 必须通过 schema 校验: {args}"
            );
        }
    }
}
