use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_common::TimeoutConfig;
use galax_plugin::GatewayCtx;
use galax_router::{Route, UpstreamTarget};

use super::handler;
use super::proxy_err;
use super::timeout::{
    resolve_connect_timeout, resolve_idle_timeout, resolve_read_timeout, resolve_tcp_keepalive,
    resolve_write_timeout,
};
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
    /// 目标主机 IP 挑选与 HttpPeer 构建阶段。
    pub(crate) async fn handle_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        handler::select_handler(ctx)
            .upstream_peer(self, session, ctx)
            .await
    }

    pub(crate) async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: &str,
        is_tls: bool,
        protocol: galax_config::UpstreamProtocol,
    ) -> pingora::Result<(String, u16, String, galax_config::UpstreamProtocol)> {
        let lb = if let Some(cached) = self.lb_handles.load().get(service_name).cloned() {
            cached
        } else {
            let created = self
                .lb_registry
                .get_or_create_load_balancer(service_name)
                .await
                .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
            let svc_owned = service_name.to_string();
            let lb_clone = created.clone();
            self.lb_handles.rcu(move |existing| {
                let mut next = (**existing).clone();
                next.insert(svc_owned.clone(), lb_clone.clone());
                Arc::new(next)
            });
            created
        };

        let pipeline = ctx.plugins.clone();
        let has_peer_filter = pipeline
            .as_ref()
            .is_some_and(|p| p.has_upstream_peer_filters());
        let has_failed_exclusions = !ctx.failed_instances.is_empty();

        let chosen_instance = if has_peer_filter || has_failed_exclusions {
            let mut instances = (*lb.healthy_instances()).clone();
            if has_failed_exclusions {
                instances.retain(|inst| !ctx.failed_instances.contains(&inst.instance_id));
            }
            if let Some(ref p) = pipeline {
                for plugin in p.upstream_peer_filters.iter() {
                    if let Err(e) = plugin
                        .upstream_peer_filter(session, &mut instances, ctx)
                        .await
                    {
                        error!(
                            "插件 [{}] 执行 upstream_peer_filter 失败: {:?}",
                            plugin.name(),
                            e
                        );
                        return Err(pingora::Error::new_str(
                            proxy_err::PLUGIN_UPSTREAM_PEER_FILTER_ERROR,
                        ));
                    }
                }
            }
            if instances.is_empty() {
                return Err(pingora::Error::new_str(proxy_err::NO_AVAILABLE_INSTANCE));
            }
            let mut ip_buf = [0u8; 16];
            let hash_key = ctx.client_ip_hash_bytes(&mut ip_buf);
            lb.choose_with_key(&instances, hash_key)
        } else {
            let mut ip_buf = [0u8; 16];
            let hash_key = ctx.client_ip_hash_bytes(&mut ip_buf);
            lb.choose_primary_with_key(hash_key)
        };

        let instance = chosen_instance
            .ok_or_else(|| pingora::Error::new_str(proxy_err::NO_AVAILABLE_INSTANCE))?;

        debug!(
            "成功挑选微服务 [{}] 后端实例: {}:{}",
            service_name, instance.ip, instance.port
        );

        let sni = if is_tls {
            // DNS 发现源:实例 metadata 中的 _dns_domain 是真实域名,用作 SNI
            instance
                .metadata
                .get("_dns_domain")
                .cloned()
                .unwrap_or_else(|| service_name.to_string())
        } else {
            String::new()
        };

        // port=0 是 DNS 发现源 port 缺省时的哨兵值:按路由 TLS 设置取默认端口。
        // 与 resolve_direct_peer 的 default_port 逻辑一致。
        let port = if instance.port == 0 {
            if is_tls { 443 } else { 80 }
        } else {
            instance.port
        };

        ctx.bind_target_instance(instance.clone(), lb.needs_conn_tracking());

        Ok((instance.ip.clone(), port, sni, protocol))
    }

    pub(crate) async fn resolve_direct_peer(
        &self,
        host: &str,
        is_tls: bool,
        protocol: galax_config::UpstreamProtocol,
    ) -> pingora::Result<(String, u16, String, galax_config::UpstreamProtocol)> {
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

        Ok((
            socket_addr.ip().to_string(),
            socket_addr.port(),
            sni,
            protocol,
        ))
    }

    /// 解析直连域名并维护正/负 TTL 缓存：
    /// 无论查询超时、OS 解析报错还是返回空列表，均先写入负缓存（`DNS_NEGATIVE_TTL`）再返回错误，
    /// 防止 DNS 故障期间请求雪崩并重复阻塞在解析超时上。
    async fn resolve_and_cache_dns(&self, domain: &str, port: u16) -> pingora::Result<SocketAddr> {
        let cache_key = format!("{domain}:{port}");
        let now = Instant::now();
        if let Some(entry) = self.dns_cache.get(&cache_key)
            && entry.expires_at > now
        {
            return pick_resolved_addr(&entry.addrs)
                .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED));
        }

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
                expires_at: now + ttl,
            },
        );

        if let Some(code) = err_code {
            return Err(pingora::Error::new_str(code));
        }
        pick_resolved_addr(&addrs)
            .ok_or_else(|| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED))
    }

    pub(crate) fn apply_peer_options(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        route: &Route,
    ) {
        let dynamic_config = self.base_config.load();
        let service_timeout = match &route.target {
            UpstreamTarget::LoadBalance { service_name, .. } => dynamic_config
                .services
                .get(service_name)
                .and_then(|s| s.timeout.as_ref()),
            _ => None,
        };
        let route_timeout = route.timeout.as_ref();
        let is_ws = route.target.is_ws();
        self.apply_peer_timeouts(peer, protocol, route_timeout, service_timeout, is_ws);
    }

    /// MCP upstream 路径的 peer 配置。
    ///
    /// 与正常路径的差异(MCP 无 matched_route 所致):
    /// - 走「服务级 > 全局 > 默认」三级优先级解析(无路由级,MCP 无 matched_route);
    /// - `is_ws` 固定 `false`:MCP `tools/call` 转发的是 OpenAPI 定义的 REST HTTP 请求,
    ///   不会是 WebSocket,套用 HTTP 默认超时语义;
    /// - H2 ALPN 仍按协议设置(与正常路径一致)。
    pub(crate) fn apply_mcp_peer_options(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        service_timeout: Option<&TimeoutConfig>,
    ) {
        self.apply_peer_timeouts(peer, protocol, None, service_timeout, false);
    }

    /// 统一的上游 peer 超时/ALPN 配置核心:按「路由级 > 服务级 > 全局 > 内置默认」
    /// 四级优先级解析全部超时项并写入 peer。两条调用路径(普通路由 / MCP)仅
    /// 在 `route_timeout` 与 `is_ws` 两个入参上不同,旧实现各写一份完整配置
    /// (40+ 行重复),超时语义演进时极易分叉,收敛到此单一实现。
    fn apply_peer_timeouts(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        route_timeout: Option<&TimeoutConfig>,
        service_timeout: Option<&TimeoutConfig>,
        is_ws: bool,
    ) {
        if protocol == galax_config::UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        let global_timeouts = self.global_timeouts.load();
        peer.options.connection_timeout = Some(resolve_connect_timeout(
            route_timeout,
            service_timeout,
            global_timeouts.connect,
        ));
        peer.options.read_timeout = Some(resolve_read_timeout(
            route_timeout,
            service_timeout,
            global_timeouts.read,
            is_ws,
        ));
        peer.options.write_timeout = Some(resolve_write_timeout(
            route_timeout,
            service_timeout,
            global_timeouts.write,
            is_ws,
        ));
        peer.options.idle_timeout =
            resolve_idle_timeout(route_timeout, service_timeout, global_timeouts.idle, is_ws);
        peer.options.tcp_keepalive = resolve_tcp_keepalive(
            route_timeout,
            service_timeout,
            global_timeouts.tcp_keepalive_idle,
            global_timeouts.tcp_keepalive_interval,
            global_timeouts.tcp_keepalive_count,
        );
    }
}
