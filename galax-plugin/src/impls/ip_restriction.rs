use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum IpPattern {
    Single(std::net::IpAddr),
    Cidr { net_ip: std::net::IpAddr, mask: u8 },
}

fn parse_ip_pattern(pattern: &str) -> anyhow::Result<IpPattern> {
    let trimmed = pattern.trim();
    if let Some((ip_str, mask_str)) = trimmed.split_once('/') {
        let mask = mask_str
            .parse::<u8>()
            .map_err(|e| anyhow::anyhow!("无效的 CIDR 掩码: {:?}", e))?;
        let net_ip = ip_str
            .parse::<std::net::IpAddr>()
            .map_err(|e| anyhow::anyhow!("无效的 CIDR 网络地址: {:?}", e))?;
        // 掩码上限按地址族校验:IPv4 最多 /32,IPv6 最多 /128
        let max_mask = match net_ip {
            std::net::IpAddr::V4(_) => 32,
            std::net::IpAddr::V6(_) => 128,
        };
        if mask > max_mask {
            anyhow::bail!("CIDR 掩码不能大于 {max_mask}(按地址族)");
        }
        Ok(IpPattern::Cidr { net_ip, mask })
    } else {
        let ip = trimmed
            .parse::<std::net::IpAddr>()
            .map_err(|e| anyhow::anyhow!("无效的 IP 地址: {:?}", e))?;
        Ok(IpPattern::Single(ip))
    }
}

fn match_ip(client_ip: &std::net::IpAddr, pattern: &IpPattern) -> bool {
    // IPv4-mapped IPv6(::ffff:1.2.3.4)归一化为 IPv4:仅当 v6 地址确实
    // 是 mapped 形式时转换(如双栈代理透传的客户端地址),否则保持原样,
    // 使 mapped 客户端能与 IPv4 单 IP/CIDR 网段模式正确匹配
    let client_ip = match client_ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => *client_ip,
        },
        _ => *client_ip,
    };
    match pattern {
        IpPattern::Single(ip) => &client_ip == ip,
        IpPattern::Cidr { net_ip, mask } => {
            // 地址族不一致时(如 IPv6 客户端 vs IPv4 网段)不匹配
            match (&client_ip, net_ip) {
                (std::net::IpAddr::V4(c), std::net::IpAddr::V4(n)) => {
                    let shift = 32 - mask;
                    if shift == 32 {
                        true
                    } else {
                        (u32::from(*c) >> shift) == (u32::from(*n) >> shift)
                    }
                }
                (std::net::IpAddr::V6(c), std::net::IpAddr::V6(n)) => {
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

pub struct IpRestrictionPlugin {
    allow_list: Option<Vec<IpPattern>>,
    deny_list: Option<Vec<IpPattern>>,
    // 原始字符串，用于在日志中回显
    raw_deny_list: Option<Vec<String>>,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头(默认 false)。
    /// 仅当网关明确部署在可信反向代理之后才可开启——否则客户端可直接伪造
    /// 这些头,白/黑名单被绕过(与 rate_limit 的 KeySpec::Ip 同一语义)。
    trust_x_forwarded_for: bool,
}

impl IpRestrictionPlugin {
    pub fn new(
        allow_list: Option<Vec<IpPattern>>,
        deny_list: Option<Vec<IpPattern>>,
        raw_deny_list: Option<Vec<String>>,
        trust_x_forwarded_for: bool,
    ) -> Self {
        Self {
            allow_list,
            deny_list,
            raw_deny_list,
            trust_x_forwarded_for,
        }
    }
}
impl GatewayPlugin for IpRestrictionPlugin {
    fn name(&self) -> &'static str {
        "IPRestriction"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 共享实现(与 rate_limit 的 KeySpec::Ip 同口径,见 impls/client_ip.rs):
            // 仅显式开启信任时读取代理头(X-Forwarded-For 首个 IP / X-Real-IP),
            // 否则取 TCP 直连地址,客户端无法伪造绕过。
            let client_ip = match crate::impls::client_ip::resolve_client_ip(
                session,
                self.trust_x_forwarded_for,
            ) {
                Some(ip) => ip,
                None => {
                    log::warn!("IPRestriction 插件拦截: 无法获取客户端 IP");
                    return Ok(PluginAction::reject(403, "Forbidden", "无法验证客户端 IP"));
                }
            };

            // 1. 优先检查黑名单
            if let Some(deny_list) = &self.deny_list {
                for (idx, pattern) in deny_list.iter().enumerate() {
                    if match_ip(&client_ip, pattern) {
                        let raw_pattern = self
                            .raw_deny_list
                            .as_ref()
                            .and_then(|list| list.get(idx))
                            .map(|s| s.as_str())
                            .unwrap_or("");
                        log::warn!(
                            "IPRestriction 插件拦截: 客户端 IP [{}] 命中了黑名单段 [{}]",
                            client_ip,
                            raw_pattern
                        );
                        return Ok(PluginAction::reject(
                            403,
                            "Forbidden",
                            &format!("您的 IP {} 已被限制访问", client_ip),
                        ));
                    }
                }
            }

            // 2. 检查白名单 (如果配置了白名单，只有在白名单内的 IP 才能通过)
            if let Some(allow_list) = &self.allow_list {
                let mut allowed = false;
                for pattern in allow_list {
                    if match_ip(&client_ip, pattern) {
                        allowed = true;
                        break;
                    }
                }
                if !allowed {
                    log::warn!(
                        "IPRestriction 插件拦截: 客户端 IP [{}] 未在白名单中",
                        client_ip
                    );
                    return Ok(PluginAction::reject(
                        403,
                        "Forbidden",
                        &format!("您的 IP {} 不在允许的访问列表中", client_ip),
                    ));
                }
            }

            Ok(PluginAction::Continue)
        })())
    }
}

type ParsedIpLists = (Option<Vec<IpPattern>>, Option<Vec<IpPattern>>);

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

fn parse_ip_lists(config: &IpRestrictionConfig) -> anyhow::Result<ParsedIpLists> {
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

impl GatewayPluginWithConfig for IpRestrictionPlugin {
    type Config = IpRestrictionConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = parse_ip_lists(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let (allow_list, deny_list) = parse_ip_lists(&config)?;

        Ok(Arc::new(IpRestrictionPlugin::new(
            allow_list,
            deny_list,
            config.deny_list,
            config.trust_x_forwarded_for,
        )))
    }
}

crate::register_plugin!(
    IpRestrictionPlugin,
    "IPRestriction",
    "IP 访问控制 (IPRestriction)",
    "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
    "security"
);

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn v4_mapped_v6_matches_v4_cidr() {
        // 回归:IPv4-mapped IPv6(::ffff:1.2.3.4)客户端此前与 IPv4 网段
        // 不匹配,CIDR 白/黑名单被绕过或误判
        let pattern = parse_ip_pattern("1.2.3.0/24").unwrap();
        let mapped = ip("::ffff:1.2.3.4");
        assert!(match_ip(&mapped, &pattern), "mapped 客户端应命中 IPv4 网段");
        assert!(
            match_ip(&ip("::ffff:1.2.3.99"), &pattern),
            "网段内 mapped 客户端应命中"
        );
        assert!(
            !match_ip(&ip("::ffff:1.3.0.4"), &pattern),
            "网段外 mapped 客户端不应命中"
        );
    }

    #[test]
    fn v4_mapped_v6_matches_v4_single() {
        let pattern = parse_ip_pattern("1.2.3.4").unwrap();
        assert!(match_ip(&ip("::ffff:1.2.3.4"), &pattern));
        assert!(!match_ip(&ip("::ffff:1.2.3.5"), &pattern));
    }

    #[test]
    fn pure_v6_does_not_match_v4_pattern() {
        // 非 mapped 的真实 v6 地址不得与 IPv4 模式匹配
        let pattern = parse_ip_pattern("1.2.3.0/24").unwrap();
        assert!(!match_ip(&ip("2001:db8::1"), &pattern));
    }

    #[test]
    fn v4_mapped_v6_matches_v6_cidr_keep_v6_semantics() {
        // mapped v6 与普通 v6 网段模式匹配走原 v6 逻辑(归一化后客户端
        // 已转 v4,不匹配 v6 网段),与"仅当映射存在时归一化"语义一致
        let pattern = parse_ip_pattern("::ffff:1.2.3.0/120").unwrap();
        assert!(!match_ip(&ip("::ffff:1.2.3.4"), &pattern));
    }
}
