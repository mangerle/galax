use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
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
    match pattern {
        IpPattern::Single(ip) => client_ip == ip,
        IpPattern::Cidr { net_ip, mask } => {
            // 地址族不一致时(如 IPv6 客户端 vs IPv4 网段)不匹配
            match (client_ip, net_ip) {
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
}

impl IpRestrictionPlugin {
    pub fn new(
        allow_list: Option<Vec<IpPattern>>,
        deny_list: Option<Vec<IpPattern>>,
        raw_deny_list: Option<Vec<String>>,
    ) -> Self {
        Self {
            allow_list,
            deny_list,
            raw_deny_list,
        }
    }
}

#[async_trait]
impl GatewayPlugin for IpRestrictionPlugin {
    fn name(&self) -> &str {
        "IPRestriction"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let client_ip = match session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip())
        {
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
    }
}

#[derive(Deserialize)]
pub struct IpRestrictionConfig {
    pub allow_list: Option<Vec<String>>,
    pub deny_list: Option<Vec<String>>,
}

impl GatewayPluginWithConfig for IpRestrictionPlugin {
    type Config = IpRestrictionConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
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

        Ok(Arc::new(IpRestrictionPlugin::new(
            allow_list,
            deny_list,
            config.deny_list,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<IpRestrictionPlugin>::new("IPRestriction") as &'static dyn PluginCreator
}
