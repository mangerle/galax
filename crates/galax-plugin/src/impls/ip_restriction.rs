use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::proxy::Session;
use std::net::IpAddr;
use std::sync::Arc;

pub use galax_plugin_schema::ip_restriction::*;

/// 合并排序后的 IP/CIDR 区间集合，热路径二分判断替代逐条线性匹配。
#[derive(Default)]
struct CompiledIpRanges {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl CompiledIpRanges {
    fn from_patterns(patterns: &[IpPattern]) -> Self {
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        for pattern in patterns {
            match pattern {
                IpPattern::Single(IpAddr::V4(ip)) => {
                    let value = u32::from(*ip);
                    v4.push((value, value));
                }
                IpPattern::Single(IpAddr::V6(ip)) => {
                    let value = u128::from(*ip);
                    v6.push((value, value));
                }
                IpPattern::Cidr {
                    net_ip: IpAddr::V4(net),
                    mask,
                } => {
                    let shift = 32u32.saturating_sub(*mask as u32);
                    let start = if shift == 32 {
                        0
                    } else {
                        u32::from(*net) >> shift << shift
                    };
                    let end = if shift == 32 {
                        u32::MAX
                    } else if shift == 0 {
                        start
                    } else {
                        start | ((1u64 << shift) - 1) as u32
                    };
                    v4.push((start, end));
                }
                IpPattern::Cidr {
                    net_ip: IpAddr::V6(net),
                    mask,
                } => {
                    let shift = 128u32.saturating_sub(*mask as u32);
                    let start = if shift == 128 {
                        0
                    } else {
                        u128::from(*net) >> shift << shift
                    };
                    let end = if shift == 128 {
                        u128::MAX
                    } else if shift == 0 {
                        start
                    } else {
                        start | ((1u128 << shift) - 1)
                    };
                    v6.push((start, end));
                }
            }
        }
        Self {
            v4: merge_ranges(v4),
            v6: merge_ranges(v6),
        }
    }

    fn contains(&self, client_ip: &IpAddr) -> bool {
        let normalized = match client_ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(*client_ip),
            IpAddr::V4(_) => *client_ip,
        };
        match normalized {
            IpAddr::V4(ip) => range_contains(&self.v4, u32::from(ip)),
            IpAddr::V6(ip) => range_contains(&self.v6, u128::from(ip)),
        }
    }
}

fn merge_ranges<T: Ord + Copy>(mut ranges: Vec<(T, T)>) -> Vec<(T, T)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(T, T)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        merged.push((start, end));
    }
    merged
}

fn range_contains<T: Ord + Copy>(ranges: &[(T, T)], value: T) -> bool {
    let index = ranges.partition_point(|&(start, _)| start <= value);
    index > 0 && ranges[index - 1].1 >= value
}

pub struct IpRestrictionPlugin {
    deny_list: Option<Vec<IpPattern>>,
    /// 预编译合并的白名单区间集合。
    allow_ranges: Option<CompiledIpRanges>,
    /// 预编译合并的黑名单区间集合。
    deny_ranges: Option<CompiledIpRanges>,
    // 原始字符串，用于在日志中回显
    raw_deny_list: Option<Vec<String>>,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头(默认 false)。
    trust_x_forwarded_for: bool,
    /// 受信代理 IP/CIDR 列表，仅在直连对端命中时采信代理头。
    trusted_proxies: Vec<IpPattern>,
}

impl IpRestrictionPlugin {
    pub fn new(config: IpRestrictionConfig) -> anyhow::Result<Self> {
        let (allow_list, deny_list) = parse_ip_lists(&config)?;
        let trusted_proxies =
            parse_trusted_proxies(config.trust_x_forwarded_for, &config.trusted_proxies)?;
        let allow_ranges = allow_list.as_deref().map(CompiledIpRanges::from_patterns);
        let deny_ranges = deny_list.as_deref().map(CompiledIpRanges::from_patterns);
        Ok(Self {
            deny_list,
            allow_ranges,
            deny_ranges,
            raw_deny_list: config.deny_list,
            trust_x_forwarded_for: config.trust_x_forwarded_for,
            trusted_proxies,
        })
    }
}
impl GatewayPlugin for IpRestrictionPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 共享实现(与 rate_limit 的 KeySpec::Ip 同口径,见 impls/client_ip.rs):
            // 仅显式开启信任时读取代理头(X-Forwarded-For 首个 IP / X-Real-IP),
            // 否则优先复用核心请求元数据缓存的 TCP 直连地址,客户端无法伪造绕过。
            let client_ip = match crate::impls::client_ip::resolve_client_ip(
                session,
                ctx,
                self.trust_x_forwarded_for,
                &self.trusted_proxies,
            ) {
                Some(ip) => ip,
                None => {
                    log::warn!("IPRestriction 插件拦截: 无法获取客户端 IP");
                    return Ok(PluginAction::reject(403, "Forbidden", "无法验证客户端 IP"));
                }
            };

            // 1. 优先检查黑名单（区间二分快速判断，仅命中拒绝冷路径回查原始文案用于日志）
            if let Some(deny_ranges) = &self.deny_ranges
                && deny_ranges.contains(&client_ip)
            {
                let matched_index = self.deny_list.as_ref().and_then(|list| {
                    list.iter()
                        .position(|pattern| match_ip(&client_ip, pattern))
                });
                let raw_pattern = matched_index
                    .and_then(|idx| self.raw_deny_list.as_ref().and_then(|list| list.get(idx)))
                    .map(String::as_str)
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

            // 2. 检查白名单 (如果配置了白名单，只有在白名单内的 IP 才能通过)
            if let Some(allow_ranges) = &self.allow_ranges
                && !allow_ranges.contains(&client_ip)
            {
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

            Ok(PluginAction::Continue)
        })())
    }
}

impl GatewayPluginWithConfig for IpRestrictionPlugin {
    type Config = IpRestrictionConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(IpRestrictionPlugin::new(config).map_err(
            |error| crate::PluginError::validation(META.name, error),
        )?))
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

    #[tokio::test]
    async fn deny_list_only_blocks_matching_and_allows_others() {
        use crate::context::{PluginCtx, PluginState, RequestCoreView};
        use crate::traits::GatewayPlugin;
        use std::net::Ipv4Addr;

        let plugin = IpRestrictionPlugin::new(IpRestrictionConfig {
            allow_list: None,
            deny_list: Some(vec!["10.0.0.0/8".to_string(), "192.0.2.9".to_string()]),
            trust_x_forwarded_for: false,
            trusted_proxies: vec![],
        })
        .expect("仅配置 denylist 应构造成功");

        let mut blocked_session = crate::impls::test_support::mock_session(
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
        )
        .await;
        let mut blocked_ctx_state = PluginState::with_active_slot(0);
        let blocked_ip = IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3));
        let blocked_view = RequestCoreView {
            direct_client_ip: Some(blocked_ip),
            client_ip_addr: Some(blocked_ip),
            ..Default::default()
        };
        let mut blocked_ctx = PluginCtx::new(blocked_view, &mut blocked_ctx_state);
        let blocked = plugin
            .request_filter(&mut blocked_session, &mut blocked_ctx)
            .resolve()
            .await
            .expect("denylist 拦截应为正常插件结果");
        assert!(
            matches!(blocked, PluginAction::ShortCircuit { status: 403, .. }),
            "命中 deny_list 应返回 403"
        );

        let mut allowed_session = crate::impls::test_support::mock_session(
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
        )
        .await;
        let mut allowed_ctx_state = PluginState::with_active_slot(0);
        let allowed_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let allowed_view = RequestCoreView {
            direct_client_ip: Some(allowed_ip),
            client_ip_addr: Some(allowed_ip),
            ..Default::default()
        };
        let mut allowed_ctx = PluginCtx::new(allowed_view, &mut allowed_ctx_state);
        let allowed = plugin
            .request_filter(&mut allowed_session, &mut allowed_ctx)
            .resolve()
            .await
            .expect("未命中 deny_list 应放行");
        assert!(
            matches!(allowed, PluginAction::Continue),
            "仅配置 deny_list 时未命中 IP 应继续转发"
        );
    }
}
