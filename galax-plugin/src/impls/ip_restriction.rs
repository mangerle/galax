use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::proxy::Session;
use std::sync::Arc;

pub use galax_plugin_schema::ip_restriction::*;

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

impl GatewayPluginWithConfig for IpRestrictionPlugin {
    type Config = IpRestrictionConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        galax_plugin_schema::ip_restriction::parse_ip_lists(&config)
            .map(|_| ())
            .map_err(crate::PluginError::from)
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
    galax_plugin_schema::ip_restriction::META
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
