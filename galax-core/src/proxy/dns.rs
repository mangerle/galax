use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::Notify;

use galax_model::UpstreamProtocol;

use super::proxy_err;
use crate::engine::ProxyEngine;

/// Direct 域名解析缓存条目。
#[derive(Clone)]
pub(crate) struct DnsCacheEntry {
    pub addrs: Vec<SocketAddr>,
    /// 缓存到期时刻(单调时钟)
    pub expires_at: Instant,
}

/// 多 A 记录轮换:固定取第一个 IP 时,某个 IP 挂掉后该路由持续失败直到
/// DNS 记录变化;原子游标取模轮换,失败可迁移。空列表(负缓存)返回 None。
fn pick_resolved_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    static DNS_CURSOR: AtomicUsize = AtomicUsize::new(0);
    if addrs.is_empty() {
        return None;
    }
    let idx = DNS_CURSOR.fetch_add(1, Ordering::Relaxed);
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
        target: &crate::engine::CompiledDirectTarget,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        match target {
            crate::engine::CompiledDirectTarget::SocketAddr(addr) => {
                let sni = if is_tls {
                    addr.ip().to_string()
                } else {
                    String::new()
                };
                Ok((*addr, sni, protocol))
            }
            crate::engine::CompiledDirectTarget::Domain {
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
            crate::engine::CompiledDirectTarget::Invalid(err_code) => {
                Err(pingora::Error::new_str(err_code))
            }
        }
    }

    pub(crate) async fn resolve_direct_peer(
        &self,
        host: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        let default_port: u16 = if is_tls { 443 } else { 80 };

        let (socket_addr, sni) = if let Ok(addr) = SocketAddr::from_str(host) {
            (addr, addr.ip().to_string())
        } else {
            let (domain, port) = if host.starts_with('[') {
                // 带方括号的 IPv6: 如 "[::1]" 或 "[2001:db8::1]:8080"
                if let Some((inner, p)) = host.strip_prefix('[').and_then(|s| s.split_once(']')) {
                    if inner.parse::<Ipv6Addr>().is_err() {
                        return Err(pingora::Error::new_str(proxy_err::INVALID_IPV6_LITERAL));
                    }
                    if p.is_empty() {
                        (inner.to_string(), default_port)
                    } else if let Some(port_str) = p.strip_prefix(':') {
                        let port = port_str
                            .parse::<u16>()
                            .map_err(|_| pingora::Error::new_str(proxy_err::INVALID_PORT))?;
                        (inner.to_string(), port)
                    } else {
                        return Err(pingora::Error::new_str(proxy_err::INVALID_PORT));
                    }
                } else {
                    return Err(pingora::Error::new_str(proxy_err::INVALID_IPV6_LITERAL));
                }
            } else {
                // 裸 IPv6 字面量(无方括号,如 2001:db8::1):显式识别为配置错误。
                if host.parse::<Ipv6Addr>().is_ok() {
                    return Err(pingora::Error::new_str(proxy_err::INVALID_IPV6_LITERAL));
                }
                // 显式端口非法时直接报错,避免静默回退默认端口把请求发往错误目标。
                match host.rsplit_once(':') {
                    Some((d, p)) => {
                        let port = p
                            .parse::<u16>()
                            .map_err(|_| pingora::Error::new_str(proxy_err::INVALID_PORT))?;
                        (d.to_string(), port)
                    }
                    None => (host.to_string(), default_port),
                }
            };

            let resolved = self.resolve_and_cache_dns(&domain, port).await?;
            (resolved, domain)
        };

        Ok((socket_addr, sni, protocol))
    }

    /// 解析直连域名并维护正/负 TTL 缓存：
    /// 无论查询超时、OS 解析报错还是返回空列表，均先写入负缓存（`DNS_NEGATIVE_TTL`）再返回错误，
    /// 防止 DNS 故障期间请求雪崩并重复阻塞在解析超时上。
    async fn resolve_and_cache_dns(&self, domain: &str, port: u16) -> pingora::Result<SocketAddr> {
        let cache_key: Arc<str> = Arc::from(format!("{domain}:{port}"));
        self.resolve_and_cache_dns_keyed(domain, cache_key, port)
            .await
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
                .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED));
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
                        .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED));
                }
                let _ = tokio::time::timeout(Duration::from_secs(6), notified).await;
                if let Some(fresh) = self.dns_cache.get(&cache_key)
                    && fresh.expires_at > Instant::now()
                {
                    return pick_resolved_addr(&fresh.addrs)
                        .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED));
                }
                return Err(pingora::Error::new_str(proxy_err::DNS_RESOLVE_TIMED_OUT));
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

        let (addrs, err_code) = match lookup_res {
            Ok(Ok(iter)) => {
                let collected: Vec<SocketAddr> = iter.collect();
                if collected.is_empty() {
                    (collected, Some(proxy_err::DNS_RESOLVE_FAILED))
                } else {
                    (collected, None)
                }
            }
            Ok(Err(_)) => (Vec::new(), Some(proxy_err::DNS_RESOLVE_FAILED)),
            Err(_) => (Vec::new(), Some(proxy_err::DNS_RESOLVE_TIMED_OUT)),
        };

        let ttl = if err_code.is_some() {
            DNS_NEGATIVE_TTL
        } else {
            DNS_CACHE_TTL
        };
        self.dns_cache.insert(
            cache_key,
            DnsCacheEntry {
                addrs: addrs.clone(),
                expires_at: Instant::now() + ttl,
            },
        );

        if let Some(code) = err_code {
            return Err(pingora::Error::new_str(code));
        }
        pick_resolved_addr(&addrs)
            .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED))
    }
}
