//! Header 插件配置类型、展示元数据与纯配置校验。

use std::str::FromStr;

use http::header::{HeaderName, HeaderValue};
use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// Header 修饰操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderAction {
    Add,
    Set,
    Remove,
}

/// Header 修饰目标阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderTarget {
    Request,
    Response,
}

/// 单条 Header 修饰规则配置。
#[derive(Deserialize)]
pub struct HeaderRule {
    pub action: HeaderAction,
    pub target: HeaderTarget,
    pub name: String,
    pub value: Option<String>,
}

/// Header 插件配置。
#[derive(Deserialize)]
pub struct HeaderConfig {
    pub rules: Vec<HeaderRule>,
}

/// 展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "Header",
    title: "Header 头修饰 (Header)",
    description: "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
    category: "traffic",
};

/// 校验并解析 HTTP 请求/响应头名（统一配置期解析与中文错误信息）。
fn parse_header_name(raw: &str, label: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_str(raw).map_err(|error| anyhow::anyhow!("无效的{label} [{}]: {}", raw, error))
}

/// 校验单条 Header 规则并解析其头名与头值。
///
/// # Errors
/// Header 名非法、Header 值非法，或 Add/Set 操作缺少 Header 值时返回中文错误。
pub fn parse_rule_fields(rule: &HeaderRule) -> anyhow::Result<(HeaderName, Option<HeaderValue>)> {
    let header_name = parse_header_name(&rule.name, "Header 键")?;

    let header_value = if let Some(ref val_str) = rule.value {
        let val = HeaderValue::from_str(val_str)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", val_str, e))?;
        Some(val)
    } else {
        if rule.action != HeaderAction::Remove {
            anyhow::bail!("当操作类型为 Add 或 Set 时，Header 值不能为空");
        }
        None
    };
    Ok((header_name, header_value))
}

/// 校验 Header 配置中的全部规则。
///
/// # Errors
/// 任一条规则的头名、头值或操作值约束非法时返回中文错误。
pub fn validate_header_config(config: &HeaderConfig) -> anyhow::Result<()> {
    for rule in &config.rules {
        let _ = parse_rule_fields(rule)?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 Header 配置。
///
/// # Errors
/// 配置反序列化失败或规则校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: HeaderConfig = parse_plugin_config::<HeaderConfig>(META.name, args)?;
    validate_header_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
