use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;
use tokio::sync::Notify;

use galax_lb::{CompiledBackendSet, LbNode, LbPolicy, ServiceLoadBalancer};
use galax_model::{TimeoutConfig, UpstreamProtocol};
use galax_plugin::{PeerCandidateSelection, PeerCandidates, PluginPhase};

use super::ProxyCtx;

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

/// 将已选节点解析为可直接用于 Pingora 的 SocketAddr。
fn peer_socket_addr(node: &LbNode, is_tls: bool) -> pingora::Result<SocketAddr> {
    match node.socket_addr(is_tls) {
        Some(addr) => Ok(addr),
        None => {
            let port = node.instance.effective_port(is_tls);
            let ip = node
                .instance
                .ip
                .parse()
                .map_err(|_| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED))?;
            Ok(SocketAddr::new(ip, port))
        }
    }
}

/// TLS 上游优先使用节点 SNI，未配置时回落服务名。
fn peer_sni(node: &LbNode, service_name: &str, is_tls: bool) -> String {
    if is_tls {
        node.instance
            .sni_host
            .clone()
            .unwrap_or_else(|| service_name.to_string())
    } else {
        String::new()
    }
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
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        ctx.route_executor().upstream_peer(self, session, ctx).await
    }

    pub(crate) async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        let (lb, policy) = self.resolve_lb_binding(ctx, service_name).await?;
        let has_peer_filter = ctx
            .plugins()
            .is_some_and(|plugins| plugins.has_upstream_peer_filters());
        let has_failed_exclusions = !ctx.failed_instances().is_empty();
        let (node, track_conns) = if has_peer_filter || has_failed_exclusions {
            self.select_filtered_peer(session, ctx, &lb, policy).await?
        } else {
            self.select_primary_peer(ctx, &lb, policy)?
        };

        let socket_addr = peer_socket_addr(&node, is_tls)?;
        debug!(
            "成功挑选微服务 [{}] 后端实例: {}",
            service_name, socket_addr
        );
        let sni = peer_sni(&node, service_name, is_tls);

        let guard = if track_conns {
            Some(node.acquire_in_flight())
        } else {
            None
        };
        ctx.bind_target_instance(node.instance.clone(), guard);

        Ok((socket_addr, sni, protocol))
    }

    /// 解析当前请求应使用的负载均衡器和代际固定策略。
    async fn resolve_lb_binding(
        &self,
        ctx: &ProxyCtx,
        service_name: &str,
    ) -> pingora::Result<(Arc<ServiceLoadBalancer>, LbPolicy)> {
        if let Some(binding) = ctx.compiled_lb() {
            if let Some(prebound) = binding.lb.as_ref() {
                return Ok((prebound.clone(), binding.policy));
            }
            let lb = self
                .lb_registry()
                .get_or_create_load_balancer(service_name)
                .await
                .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
            return Ok((lb, binding.policy));
        }

        let lb = self
            .lb_registry()
            .get_or_create_load_balancer(service_name)
            .await
            .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
        let policy = lb.policy();
        Ok((lb, policy))
    }

    /// 无插件过滤且无失败节点排除时，走单次编译快照选点快路径。
    fn select_primary_peer(
        &self,
        ctx: &ProxyCtx,
        lb: &ServiceLoadBalancer,
        policy: LbPolicy,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let mut ip_buf = [0u8; 16];
        let hash_key = ctx.plugin.client_ip_hash_bytes(&mut ip_buf);
        lb.select_primary_with_policy(policy, hash_key)
            .ok_or_else(|| pingora::Error::new_str(proxy_err::NO_AVAILABLE_INSTANCE))
    }

    /// 在插件候选过滤或失败节点排除存在时执行带候选视图的选点。
    async fn select_filtered_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        lb: &ServiceLoadBalancer,
        policy: LbPolicy,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let compiled = lb.healthy_nodes_for_policy(policy);
        let candidates = self.build_peer_candidates(session, ctx, &compiled)?;
        if candidates.is_empty() {
            return Err(pingora::Error::new_str(proxy_err::NO_AVAILABLE_INSTANCE));
        }

        let mut ip_buf = [0u8; 16];
        let hash_key = ctx.plugin.client_ip_hash_bytes(&mut ip_buf);
        let picked = match candidates.into_selection(compiled.nodes.len()) {
            PeerCandidateSelection::Bitmask(mask) => compiled.choose_by_bitmask(mask, hash_key),
            PeerCandidateSelection::Indices(indices) => {
                compiled.choose_by_indices(&indices, hash_key)
            }
        }
        .ok_or_else(|| pingora::Error::new_str(proxy_err::NO_AVAILABLE_INSTANCE))?;
        Ok((picked, compiled.track_conns))
    }

    /// 构建候选节点视图并串行执行 `upstream_peer_filter` 插件。
    fn build_peer_candidates<'a>(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        compiled: &'a CompiledBackendSet,
    ) -> pingora::Result<PeerCandidates<'a>> {
        let failed_list = ctx.failed_instances();
        let mut candidates = PeerCandidates::from_indexed(
            compiled
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, node)| {
                    failed_list.is_empty() || !failed_list.contains(&node.instance.instance_id)
                })
                .map(|(index, node)| (index, node.instance.as_ref())),
        );

        if let Some(matched) = ctx.matched_entry.as_ref() {
            for entry in matched.data.plugins.upstream_peer_filters.iter() {
                ctx.plugin.set_active_slot(entry.slot);
                if let Err(plugin_error) =
                    entry
                        .plugin
                        .upstream_peer_filter(session, &mut candidates, &mut ctx.plugin)
                {
                    if entry
                        .plugin
                        .error_policy(PluginPhase::UpstreamPeer)
                        .should_abort()
                    {
                        error!(
                            "插件 [{}] 执行 upstream_peer_filter 失败，按 Fail-Closed 策略终止选点: {:?}",
                            entry.plugin.name(),
                            plugin_error
                        );
                        return Err(pingora::Error::new_str(
                            proxy_err::PLUGIN_UPSTREAM_PEER_FILTER_ERROR,
                        ));
                    }
                    log::warn!(
                        "插件 [{}] 执行 upstream_peer_filter 失败，按 Fail-Open 策略跳过: {:?}",
                        entry.plugin.name(),
                        plugin_error
                    );
                }
            }
        }
        Ok(candidates)
    }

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
        protocol: UpstreamProtocol,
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
        protocol: UpstreamProtocol,
        route_timeout: Option<&TimeoutConfig>,
        service_timeout: Option<&TimeoutConfig>,
        is_ws: bool,
    ) {
        if protocol == UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        let global_timeouts = self.state.load().global_timeouts.clone();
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
