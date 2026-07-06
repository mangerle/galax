use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

pub struct IPRestrictionPlugin {
    allow_list: Option<Vec<String>>,
    deny_list: Option<Vec<String>>,
}

impl IPRestrictionPlugin {
    pub fn new(allow_list: Option<Vec<String>>, deny_list: Option<Vec<String>>) -> Self {
        Self {
            allow_list,
            deny_list,
        }
    }

    // 辅助函数，用来判断 client_ip 是否匹配给定的 pattern（支持精确 IP 和 IPv4 CIDR）
    fn match_ip(&self, client_ip: &std::net::IpAddr, pattern: &str) -> bool {
        let pattern_trimmed = pattern.trim();
        if pattern_trimmed == client_ip.to_string() {
            return true;
        }

        // 尝试解析为 CIDR，例如 192.168.1.0/24
        if let Some((ip_str, mask_str)) = pattern_trimmed.split_once('/')
            && let (Ok(cidr_ip), Ok(mask)) =
                (ip_str.parse::<std::net::IpAddr>(), mask_str.parse::<u8>())
            && let (std::net::IpAddr::V4(c_ip), std::net::IpAddr::V4(net_ip)) = (client_ip, cidr_ip)
            && mask <= 32
        {
            let c_u32 = u32::from(*c_ip);
            let net_u32 = u32::from(net_ip);
            let shift = 32 - mask;
            if shift == 32 {
                return true;
            } else {
                return (c_u32 >> shift) == (net_u32 >> shift);
            }
        }
        // 本插件主要支持常见的 IPv4 CIDR 格式
        false
    }
}

#[async_trait]
impl GatewayPlugin for IPRestrictionPlugin {
    fn name(&self) -> &str {
        "IPRestriction"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let client_ip = match session.client_addr() {
            Some(addr) => {
                let addr_str = addr.to_string();
                let ip_str = if addr_str.contains(']') {
                    // IPv6 address, e.g. [::1]:12345
                    addr_str
                        .split(']')
                        .next()
                        .map(|s| s.trim_start_matches('['))
                        .unwrap_or(&addr_str)
                } else {
                    // IPv4 address, e.g. 127.0.0.1:12345
                    addr_str.split(':').next().unwrap_or(&addr_str)
                };
                match ip_str.parse::<std::net::IpAddr>() {
                    Ok(ip) => ip,
                    Err(e) => {
                        log::warn!(
                            "IPRestriction 插件解析客户端 IP 失败 [{}]: {:?}",
                            addr_str,
                            e
                        );
                        return Ok(PluginAction::ShortCircuit {
                            status: 403,
                            body: "{\"error\": \"Forbidden\", \"message\": \"无法验证客户端 IP\"}"
                                .to_string(),
                            headers: None,
                        });
                    }
                }
            }
            None => {
                log::warn!("IPRestriction 插件拦截: 无法获取客户端 IP");
                return Ok(PluginAction::ShortCircuit {
                    status: 403,
                    body: "{\"error\": \"Forbidden\", \"message\": \"无法验证客户端 IP\"}"
                        .to_string(),
                    headers: None,
                });
            }
        };

        // 1. 优先检查黑名单
        if let Some(deny_list) = &self.deny_list {
            for pattern in deny_list {
                if self.match_ip(&client_ip, pattern) {
                    log::warn!(
                        "IPRestriction 插件拦截: 客户端 IP [{}] 命中了黑名单段 [{}]",
                        client_ip,
                        pattern
                    );
                    return Ok(PluginAction::ShortCircuit {
                        status: 403,
                        body: format!(
                            "{{\"error\": \"Forbidden\", \"message\": \"您的 IP {} 已被限制访问\"}}",
                            client_ip
                        ),
                        headers: None,
                    });
                }
            }
        }

        // 2. 检查白名单 (如果配置了白名单，只有在白名单内的 IP 才能通过)
        if let Some(allow_list) = &self.allow_list {
            let mut allowed = false;
            for pattern in allow_list {
                if self.match_ip(&client_ip, pattern) {
                    allowed = true;
                    break;
                }
            }
            if !allowed {
                log::warn!(
                    "IPRestriction 插件拦截: 客户端 IP [{}] 未在白名单中",
                    client_ip
                );
                return Ok(PluginAction::ShortCircuit {
                    status: 403,
                    body: format!(
                        "{{\"error\": \"Forbidden\", \"message\": \"您的 IP {} 不在允许的访问列表中\"}}",
                        client_ip
                    ),
                    headers: None,
                });
            }
        }

        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct IPRestrictionConfig {
    pub allow_list: Option<Vec<String>>,
    pub deny_list: Option<Vec<String>>,
}

impl GatewayPluginWithConfig for IPRestrictionPlugin {
    type Config = IPRestrictionConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(IPRestrictionPlugin::new(
            config.allow_list,
            config.deny_list,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<IPRestrictionPlugin>::new("IPRestriction") as &'static dyn PluginCreator
}
