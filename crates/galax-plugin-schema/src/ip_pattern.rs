//! 共享 IP/CIDR 匹配与可信代理校验原语。

use std::net::IpAddr;

/// 单个 IP 或 CIDR 网段匹配模式。
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// 校验并解析可信代理网段列表。
///
/// # 设计原理（Why）
/// 代理头 `X-Forwarded-For` / `X-Real-IP` 仅在直连对端属于受信代理时才可采信。
/// 开启 `trust_x_forwarded_for` 时必须显式给出 `trusted_proxies`，避免客户端
/// 直接连接网关伪造代理头绕过 IP 白/黑名单与限流。
///
/// # Errors
/// 开启信任代理但列表为空，或任一 IP/CIDR 文案解析失败时返回中文错误。
pub fn parse_trusted_proxies(
    trust_x_forwarded_for: bool,
    trusted_proxies: &[String],
) -> anyhow::Result<Vec<IpPattern>> {
    if trust_x_forwarded_for && trusted_proxies.is_empty() {
        anyhow::bail!(
            "开启 trust_x_forwarded_for 时必须配置非空的 trusted_proxies 可信代理 IP/CIDR 列表"
        );
    }
    if trusted_proxies.is_empty() {
        return Ok(Vec::new());
    }
    let parsed = trusted_proxies
        .iter()
        .map(|pattern| parse_ip_pattern(pattern))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if trust_x_forwarded_for {
        Ok(parsed)
    } else {
        Ok(Vec::new())
    }
}
