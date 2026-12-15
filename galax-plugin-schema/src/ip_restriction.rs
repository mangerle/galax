//! IPRestriction 插件配置类型、展示元数据与纯配置校验。

use std::net::IpAddr;

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// 单个 IP 或 CIDR 网段匹配模式。
#[derive(Clone, Debug)]
pub enum IpPattern {
    Single(IpAddr),
    Cidr { net_ip: IpAddr, mask: u8 },
}

/// 解析单个 IP 或 CIDR 文案为匹配模式。
///
/// # Errors
/// 掩码或网络地址解析失败、或掩码超过地址族上限时返回中文错误。
pub fn parse_ip_pattern(pattern: &str) -> anyhow::Result<IpPattern> {
    let trimmed = pattern.trim();
    if let Some((ip_str, mask_str)) = trimmed.split_once('/') {
        let mask = mask_str
            .parse::<u8>()
            .map_err(|e| anyhow::anyhow!("无效的 CIDR 掩码: {:?}", e))?;
        let net_ip = ip_str
            .parse::<IpAddr>()
            .map_err(|e| anyhow::anyhow!("无效的 CIDR 网络地址: {:?}", e))?;
        // 掩码上限按地址族校验:IPv4 最多 /32,IPv6 最多 /128
        let max_mask = match net_ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if mask > max_mask {
            anyhow::bail!("CIDR 掩码不能大于 {max_mask}(按地址族)");
        }
        Ok(IpPattern::Cidr { net_ip, mask })
    } else {
        let ip = trimmed
            .parse::<IpAddr>()
            .map_err(|e| anyhow::anyhow!("无效的 IP 地址: {:?}", e))?;
        Ok(IpPattern::Single(ip))
    }
}

/// 判断客户端 IP 是否命中 IP/CIDR 匹配模式。
pub fn match_ip(client_ip: &IpAddr, pattern: &IpPattern) -> bool {
    // IPv4-mapped IPv6(::ffff:1.2.3.4)归一化为 IPv4:仅当 v6 地址确实
    // 是 mapped 形式时转换(如双栈代理透传的客户端地址),否则保持原样,
    // 使 mapped 客户端能与 IPv4 单 IP/CIDR 网段模式正确匹配
    let client_ip = match client_ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => *client_ip,
        },
        _ => *client_ip,
    };
    match pattern {
        IpPattern::Single(ip) => &client_ip == ip,
        IpPattern::Cidr { net_ip, mask } => {
            // 地址族不一致时(如 IPv6 客户端 vs IPv4 网段)不匹配
            match (&client_ip, net_ip) {
                (IpAddr::V4(c), IpAddr::V4(n)) => {
                    let shift = 32 - mask;
                    if shift == 32 {
                        true
                    } else {
                        (u32::from(*c) >> shift) == (u32::from(*n) >> shift)
                    }
                }
                (IpAddr::V6(c), IpAddr::V6(n)) => {
                    let shift = 128 - mask;
                    if shift == 128 {
                        true
                    } else {
                        (u128::from(*c) >> shift) == (u128::from(*n) >> shift)
                    }
                }
                _ => false,
            }
        }
    }
}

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
}

/// 校验并解析黑白名单配置。
///
/// # Errors
/// `allow_list` 为空列表，或任一 IP/CIDR 文案解析失败时返回中文错误。
pub fn parse_ip_lists(config: &IpRestrictionConfig) -> anyhow::Result<ParsedIpLists> {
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
    let config: IpRestrictionConfig = parse_plugin_config::<IpRestrictionConfig>(META.name, args)?;
    let _ = parse_ip_lists(&config)?;
    Ok(())
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
