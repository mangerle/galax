//! TrafficRouting 插件配置类型、展示元数据与纯配置校验模块。

use std::collections::HashMap;

use http::header::HeaderName;
use serde::Deserialize;

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// TrafficRouting 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "TrafficRouting",
    title: "全链路流量路由 (TrafficRouting)",
    description: "统一灰度发布、全链路流量染色与泳道隔离，支持多维规则匹配、W3C Baggage 透传与级联降级回退。",
    category: "traffic",
};

/// 默认上游物理实例 metadata 中对应的流量标签 Key。
pub fn default_meta_key() -> String {
    "lane".to_string()
}

/// 默认提取与透传用的请求头名称列表。
pub fn default_routing_headers() -> Vec<String> {
    vec![
        "x-traffic-lane".to_string(),
        "x-traffic-color".to_string(),
        "x-gray-version".to_string(),
        "baggage".to_string(),
    ]
}

pub use galax_model::predicates::{HeaderMatch, RegexSpec};

/// 单条流量路由与染色匹配规则。
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingRule {
    /// 规则名称
    #[serde(default)]
    pub name: String,
    /// 目标流量标签（例如 "gray"、"canary" 或 "dev-feature-a"）
    #[serde(alias = "target_lane")]
    pub target_tag: String,
    /// 规则优先级，数值越小越优先匹配
    #[serde(default)]
    pub order: i32,
    /// 请求头匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub headers: HashMap<String, HeaderMatch>,
    /// URL 查询参数匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub query: HashMap<String, HeaderMatch>,
    /// Cookie 匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub cookies: HashMap<String, HeaderMatch>,
    /// 流量百分比切分 (0~100)
    #[serde(default)]
    pub percentage: Option<u8>,
}

/// 统一全链路流量路由与染色插件配置（整合灰度、染色与泳道隔离）。
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficRoutingConfig {
    /// 上游物理实例 metadata 中对应的流量标签 Key（默认 "lane"）
    #[serde(default = "default_meta_key")]
    pub meta_key: String,

    /// 流量染色与路由规则列表（按 order 升序评估）
    #[serde(default)]
    pub rules: Vec<RoutingRule>,

    /// 未匹配任何规则时的默认流量标签（为空表示进入基线无标签节点）
    #[serde(default, alias = "default_lane")]
    pub default_tag: Option<String>,

    /// 级联回退链映射：针对特定标签指定降级顺序，例如 { "dev-a": ["staging", "baseline"] }
    #[serde(default)]
    pub fallback_chains: HashMap<String, Vec<String>>,

    /// 全局默认级联回退链（若当前标签在 fallback_chains 中未单独配置）
    #[serde(default)]
    pub default_fallback_chain: Vec<String>,

    /// 是否自动向请求头注入透传染色头与 W3C Baggage（默认 true）
    #[serde(default = "crate::default_true")]
    pub inject_headers: bool,

    /// 提取与透传用的请求头名称列表
    #[serde(default = "default_routing_headers", alias = "lane_headers")]
    pub routing_headers: Vec<String>,

    /// 当级联回退链均无可用节点时，是否自动回退全量健康实例（默认 true，false 时返回 503）
    #[serde(default = "crate::default_true")]
    pub auto_fallback: bool,
}

/// 校验流量路由配置并解析 `routing_headers` 为强类型 HTTP 头名（供构建与预检共用）。
///
/// # Errors
/// `meta_key` 为空、`routing_headers` 包含空名称或非法 HTTP 头名时返回错误。
pub fn validate_and_parse_headers(
    config: &TrafficRoutingConfig,
) -> anyhow::Result<Vec<HeaderName>> {
    if config.meta_key.trim().is_empty() {
        anyhow::bail!("TrafficRouting: meta_key 不能为空");
    }
    let mut parsed_headers = Vec::with_capacity(config.routing_headers.len());
    for raw in &config.routing_headers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("TrafficRouting: routing_headers 不能包含空名称");
        }
        parsed_headers.push(parse_header_name(
            trimmed,
            "TrafficRouting routing_headers",
        )?);
    }
    Ok(parsed_headers)
}

/// 校验流量路由插件配置语义合法性。
///
/// # Errors
/// `meta_key` 为空、`routing_headers` 包含空名称或非法 HTTP 头名时返回错误。
pub fn validate_traffic_routing_config(config: &TrafficRoutingConfig) -> anyhow::Result<()> {
    validate_and_parse_headers(config)?;
    for (index, rule) in config.rules.iter().enumerate() {
        if rule.target_tag.trim().is_empty() {
            anyhow::bail!(
                "TrafficRouting 第 {} 条规则的 target_tag 不能为空",
                index + 1
            );
        }
        if rule.percentage.is_some_and(|percentage| percentage > 100) {
            anyhow::bail!(
                "TrafficRouting 第 {} 条规则的 percentage 必须在 0..=100 范围内",
                index + 1
            );
        }
        for header_name in rule.headers.keys() {
            parse_header_name(header_name, "TrafficRouting 规则 headers 键")?;
        }
        for query_key in rule.query.keys() {
            if query_key.trim().is_empty() {
                anyhow::bail!("TrafficRouting 规则 query 键不能为空");
            }
        }
        for cookie_key in rule.cookies.keys() {
            if cookie_key.trim().is_empty() {
                anyhow::bail!("TrafficRouting 规则 cookies 键不能为空");
            }
        }
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 TrafficRouting 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: TrafficRoutingConfig = parse_plugin_config(args)?;
    validate_traffic_routing_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
