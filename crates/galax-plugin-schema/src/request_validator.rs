//! 请求体 JSON Schema 校验插件配置类型、展示元数据与纯配置校验模块。

use crate::{PluginMeta, PluginSchema, parse_plugin_config};
use jsonschema::{canonical::Satisfiability, canonicalize};
use serde::Deserialize;

fn default_400() -> u16 {
    400
}

fn default_body_limit() -> usize {
    4 * 1024 * 1024 // 默认 4MB
}

/// 请求体 JSON Schema 校验插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct RequestValidatorConfig {
    /// JSON Schema 定义（内联 JSON 对象）
    pub schema: serde_json::Value,
    /// 校验失败时的 HTTP 状态码，默认 400
    #[serde(default = "default_400")]
    pub reject_status: u16,
    /// 是否在响应体中返回详细的校验错误信息，默认 true
    #[serde(default = "crate::default_true")]
    pub verbose_error: bool,
    /// 请求体最大处理大小（字节），超过则拒绝请求，默认 4MB
    #[serde(default = "default_body_limit")]
    pub max_body_size: usize,
}

/// 校验配置并编译 JSON Schema（供构建与控制台预检共用）。
///
/// 除字段范围检查外，还会一次性编译 Schema 并在配置期用规范化引擎静态检测恒假 Schema，
/// 避免矛盾规则导致所有请求被全量误拦截；编译器仅作为校验结果使用，不持有运行期实例。
/// 校验 `RequestValidatorConfig` 并返回一次性编译的 JSON Schema Validator（消除重复编译）。
///
/// # Errors
/// 状态码不在 `[200, 599]`、`max_body_size` 为 0、Schema 无法编译或恒假时返回中文错误。
pub fn validate_and_compile_validator(
    config: &RequestValidatorConfig,
) -> anyhow::Result<jsonschema::Validator> {
    if !(200..=599).contains(&config.reject_status) {
        anyhow::bail!(
            "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
            config.reject_status
        );
    }

    if config.max_body_size == 0 {
        anyhow::bail!("max_body_size 不能为 0");
    }

    // 构造期一次性编译 JSON Schema 为 Validator，运行时零编译开销
    let validator = jsonschema::validator_for(&config.schema)
        .map_err(|e| anyhow::anyhow!("编译 JSON Schema 失败: {:?}", e))?;

    // 利用规范化引擎在配置期静态检测恒假 Schema，防止矛盾规则导致所有请求被全量误拦截
    if let Ok(canonical) = canonicalize(&config.schema)
        && canonical.satisfiability() == Satisfiability::No
    {
        anyhow::bail!("JSON Schema 存在逻辑矛盾，任何请求体都无法满足该规则（恒假 Schema）");
    }

    Ok(validator)
}

///
/// # Errors
/// 状态码不在 `[200, 599]`、`max_body_size` 为 0、Schema 无法编译或恒假时返回中文错误。
pub fn validate_config_fields(config: &RequestValidatorConfig) -> anyhow::Result<()> {
    let _ = validate_and_compile_validator(config)?;
    Ok(())
}

/// 请求体 Schema 校验插件静态展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "RequestValidator",
    title: "请求体 Schema 校验 (RequestValidator)",
    description: "根据配置的 JSON Schema 严格校验下游请求体，拦截非法数据并返回详细的错误路径与信息。",
    category: "security",
};

/// 从原始 JSON 参数执行纯配置校验。
///
/// # Errors
/// 配置反序列化失败或 Schema 校验规则不合法时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: RequestValidatorConfig = parse_plugin_config(args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    PluginSchema { meta: META, validate: validate_config_args }
}
