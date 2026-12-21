use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::Notify;

use galax_lb::ShardedCursor;
use galax_model::UpstreamProtocol;

use super::ProxyErrorCode;
use crate::engine::{CompiledDirectTarget, ProxyEngine};

/// 解析直连上游字符串（`SocketAddr`、`[IPv6]:port`、`domain:port` 或裸主机名）为结构化直连目标。
///
/// 由路由编译期预解析与运行期回退路径共用，保证错误语义与 `cache_key` 规范完全一致。
pub(crate) fn parse_direct_target(host: &str, is_tls: bool) -> CompiledDirectTarget {
    let default_port: u16 = if is_tls { 443 } else { 80 };
    if let Ok(addr) = SocketAddr::from_str(host) {
        return CompiledDirectTarget::SocketAddr {
            addr,
            tls_sni: Arc::from(addr.ip().to_string()),
        };
    }
    let parsed = if host.starts_with('[') {
        // 带方括号的 IPv6: 如 "[::1]" 或 "[2001:db8::1]:8080"
        if let Some((inner, p)) = host.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if inner.parse::<Ipv6Addr>().is_err() {
                return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidIpv6Literal.as_str());
            }
            if p.is_empty() {
                (inner, default_port)
            } else if let Some(port_str) = p.strip_prefix(':') {
                match port_str.parse::<u16>() {
                    Ok(port) => (inner, port),
                    Err(_) => {
                        return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidPort.as_str());
                    }
                }
            } else {
                return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidPort.as_str());
            }
        } else {
            return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidIpv6Literal.as_str());
        }
    } else if host.parse::<Ipv6Addr>().is_ok() {
        // 裸 IPv6 字面量（无方括号，如 `2001:db8::1`）：显式识别为配置错误。
        return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidIpv6Literal.as_str());
    } else {
        // 显式端口非法时直接报错，避免静默回退默认端口把请求发往错误目标。
        match host.rsplit_once(':') {
            Some((d, p)) => match p.parse::<u16>() {
                Ok(port) => (d, port),
                Err(_) => {
                    return CompiledDirectTarget::Invalid(ProxyErrorCode::InvalidPort.as_str());
                }
            },
            None => (host, default_port),
        }
    };
    let (domain, port) = parsed;
    CompiledDirectTarget::Domain {
        domain: Arc::from(domain),
        port,
        cache_key: Arc::from(format!("{domain}:{port}")),
    }
}

/// Direct 域名解析缓存条目。
#[derive(Clone)]
pub(crate) struct DnsCacheEntry {
    /// 以共享切片保存解析结果，缓存命中时仅递增引用计数，避免每请求克隆地址列表。
    pub addrs: Arc<[SocketAddr]>,
    /// 缓存到期时刻(单调时钟)
    pub expires_at: Instant,
}

/// 多 A 记录轮换:复用缓存行隔离的 `ShardedCursor`，消除多核并发转发到多 IP 域名时的缓存行乒乓。
fn pick_resolved_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    static DNS_CURSOR: ShardedCursor = ShardedCursor::new();
    if addrs.is_empty() {
        return None;
    }
    let idx = DNS_CURSOR.next();
    Some(addrs[idx % addrs.len()])
}

/// 正缓存 TTL:30s 内复用解析结果,到期后重新解析。
const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
/// 失败负缓存 TTL:5s 内解析失败的域名直接失败返回(快速失败),避免 DNS
/// 故障期间每个请求都挂满 5s 解析超时——请求风暴放大为长连接堆积。
const DNS_NEGATIVE_TTL: Duration = Duration::from_secs(5);

impl ProxyEngine {
    /// 使用编译期预解析的 `CompiledDirectTarget` 构建直连上游目标（热路径零解析、零 `format!`）。
    pub(crate) async fn resolve_direct_peer_compiled(
        &self,
        target: &CompiledDirectTarget,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        match target {
            CompiledDirectTarget::SocketAddr { addr, tls_sni } => {
                let sni = if is_tls {
                    tls_sni.to_string()
                } else {
                    String::new()
                };
                Ok((*addr, sni, protocol))
            }
            CompiledDirectTarget::Domain {
                domain,
                port,
                cache_key,
            } => {
                let resolved = self
                    .resolve_and_cache_dns_keyed(domain, cache_key.clone(), *port)
                    .await?;
                let sni = if is_tls {
                    domain.to_string()
                } else {
                    String::new()
                };
                Ok((resolved, sni, protocol))
            }
            CompiledDirectTarget::Invalid(err_code) => Err(pingora::Error::new_str(err_code)),
        }
    }

    pub(crate) async fn resolve_direct_peer(
        &self,
        host: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        match parse_direct_target(host, is_tls) {
            CompiledDirectTarget::SocketAddr { addr, tls_sni } => {
                Ok((addr, tls_sni.to_string(), protocol))
            }
            CompiledDirectTarget::Domain {
                domain,
                port,
                cache_key,
            } => {
                let resolved = self
                    .resolve_and_cache_dns_keyed(&domain, cache_key, port)
                    .await?;
                Ok((resolved, domain.to_string(), protocol))
            }
            CompiledDirectTarget::Invalid(err_code) => Err(pingora::Error::new_str(err_code)),
        }
    }

    async fn resolve_and_cache_dns_keyed(
        &self,
        domain: &str,
        cache_key: Arc<str>,
        port: u16,
    ) -> pingora::Result<SocketAddr> {
        let now = Instant::now();
        if let Some(entry) = self.dns_cache.get(&cache_key)
            && entry.expires_at > now
        {
            return pick_resolved_addr(&entry.addrs)
                .ok_or_else(|| ProxyErrorCode::DnsResolveFailed.into_pingora_error());
        }

        // SingleFlight：过期瞬间同一域名只放行一个 Leader 执行系统 DNS 查询，其余 Follower 等待复用缓存
        let leader_notify = match self.dns_inflight.entry(cache_key.clone()) {
            Entry::Occupied(entry) => {
                let notify = entry.get().clone();
                drop(entry);
                // 必须先注册 waited future，再复查缓存：否则 Leader 可能恰好在
                // “缓存未命中”与 awaited future 注册之间完成，notify_waiters
                // 的唤醒会永久丢失，使 Follower 无谓等待到超时。
                let notified = notify.notified();
                if let Some(fresh) = self.dns_cache.get(&cache_key)
                    && fresh.expires_at > Instant::now()
                {
                    return pick_resolved_addr(&fresh.addrs)
                        .ok_or_else(|| ProxyErrorCode::DnsResolveFailed.into_pingora_error());
                }
                let _ = tokio::time::timeout(Duration::from_secs(6), notified).await;
                if let Some(fresh) = self.dns_cache.get(&cache_key)
                    && fresh.expires_at > Instant::now()
                {
                    return pick_resolved_addr(&fresh.addrs)
                        .ok_or_else(|| ProxyErrorCode::DnsResolveFailed.into_pingora_error());
                }
                return Err(ProxyErrorCode::DnsResolveTimedOut.into_pingora_error());
            }
            Entry::Vacant(entry) => {
                let notify = Arc::new(Notify::new());
                entry.insert(notify.clone());
                notify
            }
        };

        struct DnsInflightGuard {
            inflight: Arc<DashMap<Arc<str>, Arc<Notify>>>,
            key: Arc<str>,
            notify: Arc<Notify>,
        }
        impl Drop for DnsInflightGuard {
            fn drop(&mut self) {
                self.inflight
                    .remove_if(&self.key, |_, v| Arc::ptr_eq(v, &self.notify));
                self.notify.notify_waiters();
            }
        }
        let _inflight_guard = DnsInflightGuard {
            inflight: self.dns_inflight.clone(),
            key: cache_key.clone(),
            notify: leader_notify,
        };

        // 显式超时:慢 DNS 不再无限挂起请求槽(系统 resolver 最坏阻塞到 OS 超时)。
        let lookup_res = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((domain, port)),
        )
        .await;

        let (addrs, err_code): (Arc<[SocketAddr]>, Option<ProxyErrorCode>) = match lookup_res {
            Ok(Ok(iter)) => {
                let collected: Arc<[SocketAddr]> = iter.collect();
                if collected.is_empty() {
                    (collected, Some(ProxyErrorCode::DnsResolveFailed))
                } else {
                    (collected, None)
                }
            }
            Ok(Err(_)) => (Arc::from([]), Some(ProxyErrorCode::DnsResolveFailed)),
            Err(_) => (Arc::from([]), Some(ProxyErrorCode::DnsResolveTimedOut)),
        };

        let ttl = if err_code.is_some() {
            DNS_NEGATIVE_TTL
        } else {
            DNS_CACHE_TTL
        };
        self.dns_cache.insert(
            cache_key,
            DnsCacheEntry {
                addrs: Arc::clone(&addrs),
                expires_at: Instant::now() + ttl,
            },
        );

        if let Some(code) = err_code {
            return Err(code.into_pingora_error());
        }
        pick_resolved_addr(&addrs)
            .ok_or_else(|| ProxyErrorCode::DnsResolveFailed.into_pingora_error())
    }
}
