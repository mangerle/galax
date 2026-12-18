//! IPRestriction 插件配置类型、展示元数据与纯配置校验。

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

pub use crate::ip_pattern::{IpPattern, match_ip, parse_ip_pattern, parse_trusted_proxies};

/// 解析后的白名单与黑名单模式列表。
pub type ParsedIpLists = (Option<Vec<IpPattern>>, Option<Vec<IpPattern>>);

/// IPRestriction 插件配置。
#[derive(Deserialize)]
pub struct IpRestrictionConfig {
    pub allow_list: Option<Vec<String>>,
    pub deny_list: Option<Vec<String>>,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头(默认 false)。
    /// 仅当网关明确部署在可信反向代理之后才可开启——否则客户端可直接伪造
    /// 这些头,白/黑名单被绕过(与 rate_limit 的 KeySpec::Ip 同一语义)。
    #[serde(default)]
    pub trust_x_forwarded_for: bool,
    /// 可信反向代理 IP/CIDR 列表；开启 `trust_x_forwarded_for` 时必填且非空。
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

/// 校验并解析黑白名单配置。
///
/// # Errors
/// `allow_list` 为空列表，或任一 IP/CIDR 文案解析失败时返回中文错误。
pub fn parse_ip_lists(config: &IpRestrictionConfig) -> anyhow::Result<ParsedIpLists> {
    let _ = parse_trusted_proxies(config.trust_x_forwarded_for, &config.trusted_proxies)?;
    // 空白名单 = 拒绝所有请求(Some(空) 与 None「不设白名单」语义截然不同),
    // 多为配置事故(模板占位/误清空),运行期静默全量 403 极难排查,构建期拒绝。
    if config
        .allow_list
        .as_ref()
        .is_some_and(|list| list.is_empty())
    {
        anyhow::bail!(
            "IPRestriction 配置无效: allow_list 为空列表会拒绝所有请求,\
             请移除该字段(不设白名单)或补充至少一条 IP/CIDR"
        );
    }
    let allow_list = config
        .allow_list
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|s| parse_ip_pattern(s))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let deny_list = config
        .deny_list
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|s| parse_ip_pattern(s))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok((allow_list, deny_list))
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "IPRestriction",
    title: "IP 访问控制 (IPRestriction)",
    description: "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
    category: "security",
};

/// 从 JSON 参数反序列化并校验 IPRestriction 配置。
///
/// # Errors
/// 配置反序列化失败或名单解析校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: IpRestrictionConfig = parse_plugin_config::<IpRestrictionConfig>(args)?;
    let _ = parse_ip_lists(&config)?;
    Ok(())
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
