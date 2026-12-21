//! 远程 OpenAPI URL SSRF 校验与抗 DNS Rebinding 异步解析器。

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, bail};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::Url;

/// 统一判定主机名是否属于禁止访问的 `localhost` 及其子域（含 FQDN 尾点形式）。
#[inline]
pub(super) fn is_forbidden_localhost(host: &str) -> bool {
    let normalized = host.trim_end_matches('.');
    normalized.eq_ignore_ascii_case("localhost")
        || normalized.to_ascii_lowercase().ends_with(".localhost")
}

/// 抗 DNS Rebinding TOCTOU 与 SSRF 的异步 DNS 解析器。
pub(super) struct SsrfSafeResolver;

impl Resolve for SsrfSafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if is_forbidden_localhost(&host) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("禁止访问 localhost: {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let mut verified: Vec<SocketAddr> = Vec::new();
            for addr in addrs {
                if is_private_or_restricted_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "域名 [{host}] 解析到受限私有/环回/元数据 IP [{}]",
                            addr.ip()
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                verified.push(addr);
            }
            if verified.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("域名 [{host}] 未解析到可用 IP 地址"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(verified.into_iter()) as Addrs)
        })
    }
}

/// 校验远程 OpenAPI URL 的 Scheme、主机名与字面 IP 是否满足 SSRF 防护策略。
pub fn validate_remote_url_ssrf(url_str: &str) -> Result<()> {
    let parsed =
        Url::parse(url_str).with_context(|| format!("无效的远程 OpenAPI URL: {url_str}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("远程 OpenAPI URL Scheme [{scheme}] 不合法,仅支持 http/https");
    }

    let host_str = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("远程 OpenAPI URL 缺少 Host: {url_str}"))?;

    if is_forbidden_localhost(host_str) {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的主机名 localhost");
    }

    let host_unbracketed = host_str
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Ok(ip) = host_unbracketed.parse::<IpAddr>()
        && is_private_or_restricted_ip(ip)
    {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的私有/环回/元数据 IP [{ip}]");
    }
    Ok(())
}

/// 判断 IP 是否属于禁止访问的私有、环回、链路本地、多播、保留或元数据网段。
pub fn is_private_or_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            ipv4.is_loopback()
                || ipv4.is_private()
                || ipv4.is_link_local()
                || ipv4.is_multicast()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || octets[0] == 0
                || ipv4.is_broadcast()
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                // RFC 7526 6to4 中继任播 192.88.99.0/24
                || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
                // RFC 5737 文档保留段: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
                || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
                || (octets[0] & 0xf0) == 0xf0
        }
        IpAddr::V6(ipv6) => {
            let octets = ipv6.octets();
            if let Some(ipv4) = ipv6.to_ipv4_mapped() {
                return is_private_or_restricted_ip(IpAddr::V4(ipv4));
            }
            let segments = ipv6.segments();
            ipv6.is_loopback()
                || ipv6.is_unspecified()
                || ipv6.is_multicast()
                // IPv4-compatible ::/96 可嵌入 IPv4 地址（如 ::127.0.0.1），禁止以防绕过
                || segments[..6].iter().all(|segment| *segment == 0)
                // NAT64 知名前缀 64:ff9b::/96 与本地使用前缀 64:ff9b:1::/48
                || (segments[0] == 0x0064
                    && segments[1] == 0xff9b
                    && (segments[2..4] == [0, 0] || segments[2] == 0x0001))
                // IPv4-mapped IPv6 已在上方归一化；额外禁止 IPv4-translated ::ffff:0:0:0/96
                || segments[..5] == [0, 0, 0, 0, 0xffff]
                // 唯一本地地址 fc00::/7
                || (octets[0] & 0xfe) == 0xfc
                // 链路本地单播 fe80::/10
                || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
                // 6to4 过渡网段 2002::/16
                || (octets[0] == 0x20 && octets[1] == 0x02)
                // 精确限制 2001:: 下的特殊保留块（Teredo 2001::/32、Benchmarking 2001:2::/48、文档保留 2001:db8::/32），
                // 避免误杀 2001:4860:: 等全球单播公网 IPv6 地址。
                || (octets[0] == 0x20
                    && octets[1] == 0x01
                    && ((octets[2] == 0x00 && octets[3] == 0x00)
                        || (octets[2] == 0x00
                            && octets[3] == 0x02
                            && octets[4] == 0x00
                            && octets[5] == 0x00)
                        || (octets[2] == 0x0d && octets[3] == 0xb8)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forbidden_localhost_handles_fqdn_trailing_dot_and_subdomains() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "api.localhost",
            "api.localhost.",
        ] {
            assert!(is_forbidden_localhost(host), "应拦截 {host}");
        }
        assert!(!is_forbidden_localhost("notlocalhost.example.com"));
        assert!(!is_forbidden_localhost("example.com"));
    }

    #[test]
    fn test_ssrf_validation_rejects_restricted_targets() {
        for url in [
            "ftp://example.com/api.json",
            "http://localhost/api.json",
            "http://localhost./api.json",
            "http://sub.localhost./api.json",
            "http://127.0.0.1/api.json",
            "http://10.0.0.1/api.json",
            "http://192.168.1.1/api.json",
            "http://169.254.169.254/latest/meta-data",
            "http://198.18.0.1/api.json",
            "http://198.19.255.255/api.json",
            "http://192.0.0.8/api.json",
            "http://240.0.0.1/api.json",
            "http://255.255.255.254/api.json",
            "http://192.88.99.1/api.json",
            "http://[64:ff9b::a9fe:a9fe]/api.json",
            "http://[64:ff9b:1::a9fe:a9fe]/api.json",
            "http://[::7f00:1]/api.json",
            "http://[::ffff:127.0.0.1]/api.json",
        ] {
            assert!(validate_remote_url_ssrf(url).is_err(), "应拒绝 {url}");
        }
        assert!(validate_remote_url_ssrf("https://example.com/openapi.json").is_ok());
        assert!(validate_remote_url_ssrf("https://[2001:4860:4860::8888]/openapi.json").is_ok());
        assert!(validate_remote_url_ssrf("https://[2001:db8::1]/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("https://[ff02::1]/openapi.json").is_err());
    }
}
