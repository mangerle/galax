use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_common::TimeoutConfig;
use galax_plugin::GatewayCtx;
use galax_router::{Route, UpstreamTarget};

use super::timeout::{
    resolve_connect_timeout, resolve_idle_timeout, resolve_read_timeout, resolve_tcp_keepalive,
    resolve_write_timeout,
};
use crate::engine::Gateway;
use crate::mcp;

/// Direct 域名解析缓存条目。
#[derive(Clone)]
pub(crate) struct DnsCacheEntry {
    pub addrs: Vec<SocketAddr>,
    /// 缓存到期时刻(单调时钟)
    pub expires_at: std::time::Instant,
}

/// 多 A 记录轮换:固定取第一个 IP 时,某个 IP 挂掉后该路由持续失败直到
/// DNS 记录变化;原子游标取模轮换,失败可迁移。空列表(负缓存)返回 None。
fn pick_resolved_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    static DNS_CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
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
/// 缓存容量上限:防恶意配置大量 Direct 域名撑爆内存,超限整体清空
/// (域名为配置态静态集合,清空只损失缓存不损失正确性)。
const DNS_CACHE_MAX_ENTRIES: usize = 1024;

impl Gateway {
    /// 目标主机 IP 挑选与 HttpPeer 构建阶段。
    pub(crate) async fn handle_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        // MCP 数据面:从 ctx.mcp 取上游,不依赖 matched_route(聚合入口无 route 命中)
        if let Some(state) = mcp::get_mcp_state(ctx) {
            let raw_service_name = state
                .upstream_service
                .clone()
                .ok_or_else(|| pingora::Error::new_str("McpUpstreamMissing"))?;
            // 复用与普通路由一致的 scheme 解析:lbs:// 显式声明 TLS、lb:h2:// 声明 HTTP2 等;
            // 仅"裸服务名"(无前缀)回退到 services 段配置,避免 lbs:// 被静默降级为明文。
            let (service_name, prefix_tls, prefix_protocol) =
                match UpstreamTarget::parse(&raw_service_name) {
                    UpstreamTarget::LoadBalance {
                        service_name,
                        is_tls,
                        protocol,
                    } => (service_name, Some(is_tls), Some(protocol)),
                    // 无 scheme 的裸服务名:回退 services 段配置
                    _ if !raw_service_name.contains("://") => {
                        (raw_service_name.to_string(), None, None)
                    }
                    // Direct(http://backend:8080 等):MCP upstream 只支持
                    // lb:// 前缀或裸服务名。若静默按服务名继续,select_lb_peer
                    // 会对不存在的服务建空 LB → 503,错误难排查。
                    UpstreamTarget::Direct { .. } => {
                        return Err(pingora::Error::new_str("McpUpstreamMustBeLbService"));
                    }
                    UpstreamTarget::Mcp => unreachable!("MCP upstream 不会是 mcp://"),
                };
            // clone 出 service_timeout(owned):避免跨下方 select_lb_peer 的 await 持有
            // base_config 的 ArcSwap guard(guard 非 Send,跨 await 会破坏 future 的 Send 性)。
            let (svc_tls, svc_protocol, service_timeout) = self
                .base_config
                .load()
                .services
                .get(&service_name)
                .map(|s| (s.tls, s.protocol, s.timeout.clone()))
                .unwrap_or((false, galax_config::UpstreamProtocol::Http, None));
            // scheme 前缀优先于 services 段配置
            let (is_tls, protocol) = match (prefix_tls, prefix_protocol) {
                (Some(t), Some(p)) => (t, p),
                _ => (svc_tls, svc_protocol),
            };
            let (ip, port, sni_domain, _) = self
                .select_lb_peer(session, ctx, &service_name, is_tls, protocol)
                .await?;
            let mut peer = HttpPeer::new((ip.as_str(), port), is_tls, sni_domain);
            self.apply_mcp_peer_options(&mut peer, protocol, service_timeout.as_ref());
            return Ok(Box::new(peer));
        }

        let route = ctx
            .matched_route
            .clone()
            .ok_or_else(|| pingora::Error::new_str("RouteMissing"))?;

        let is_tls = route.target.is_tls();

        let (ip, port, sni_domain, protocol) = match &route.target {
            UpstreamTarget::LoadBalance {
                service_name,
                is_tls: lb_tls,
                protocol: lb_proto,
            } => {
                self.select_lb_peer(session, ctx, service_name, *lb_tls, *lb_proto)
                    .await?
            }
            UpstreamTarget::Direct {
                host,
                is_tls: dir_tls,
                protocol: dir_proto,
            } => self.resolve_direct_peer(host, *dir_tls, *dir_proto).await?,
            UpstreamTarget::Mcp => {
                unreachable!("MCP 已在上方 ctx.mcp 分支提前返回")
            }
        };

        let peer_addr = (ip.as_str(), port);
        debug!(
            "构建连接 Peer: 地址={:?}, TLS={}, SNI={:?}, 协议={:?}",
            peer_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(peer_addr, is_tls, sni_domain);
        self.apply_peer_options(&mut peer, protocol, route.as_ref());

        Ok(Box::new(peer))
    }

    pub(crate) async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: &str,
        is_tls: bool,
        protocol: galax_config::UpstreamProtocol,
    ) -> pingora::Result<(String, u16, String, galax_config::UpstreamProtocol)> {
        let lb = self
            .lb_registry
            .get_or_create_load_balancer(service_name)
            .await
            .map_err(|_| pingora::Error::new_str("LoadBalancerError"))?;

        let healthy_instances = lb.healthy_instances();

        let plugins = ctx.plugins.clone();
        let chosen_instance = match plugins.as_deref().filter(|p| !p.is_empty()) {
            // 仅当链上存在真正实现了 upstream_peer_filter 的插件时才克隆实例列表:
            // 纯转发插件链(鉴权/限流/头处理等)直接走下方零克隆路径,
            // 避免每请求 O(N) 分配克隆整张实例表(实例上千时是热路径显著开销)。
            Some(plugins) if plugins.iter().any(|p| p.has_upstream_peer_filter()) => {
                let mut instances = (*healthy_instances).clone();
                for plugin in plugins.iter() {
                    if let Err(e) = plugin
                        .upstream_peer_filter(session, &mut instances, ctx)
                        .await
                    {
                        error!("插件 [{}] 执行失败: {:?}", plugin.name(), e);
                    }
                }
                if instances.is_empty() {
                    return Err(pingora::Error::new_str("NoAvailableInstance"));
                }
                lb.choose(&instances)
            }
            _ => {
                if healthy_instances.is_empty() {
                    return Err(pingora::Error::new_str("NoAvailableInstance"));
                }
                lb.choose(&healthy_instances)
            }
        };

        let instance = chosen_instance.ok_or_else(|| {
            error!("服务 [{}] 无可用实例", service_name);
            pingora::Error::new_str("NoAvailableInstance")
        })?;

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

        if let Some(old_inst) = ctx.target_instance.take() {
            let _ = old_inst.active_conns.fetch_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |x| Some(x.saturating_sub(1)),
            );
        }
        instance
            .active_conns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ctx.target_instance = Some(instance.clone());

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
            // 裸 IPv6 字面量(无方括号,如 2001:db8::1):不是合法域名、也无法
            // 解析端口——旧实现会被 rsplit_once(':') 截断成 ("2001:db8:", "1")
            // 后对 "2001:db8:" 做 DNS 查询,报出误导性的 DNSResolveFailed。
            // 显式识别为配置错误。
            if host.parse::<std::net::Ipv6Addr>().is_ok() {
                return Err(pingora::Error::new_str("InvalidIpv6Literal"));
            }
            // 显式端口非法时直接报错,避免静默回退默认端口把请求发往错误目标。
            let (domain, port) = match host.rsplit_once(':') {
                Some((d, p)) => {
                    let port = p
                        .parse::<u16>()
                        .map_err(|_| pingora::Error::new_str("InvalidPort"))?;
                    (d.to_string(), port)
                }
                None => (host.to_string(), default_port),
            };

            // TTL 缓存(host:port 为 key):旧实现每请求一次完整 lookup_host,
            // 高 QPS 直连路由 + 慢 DNS(100ms 级)时每请求白付解析延迟,
            // DNS 故障时全部请求挂 5s 解析超时。
            let cache_key = format!("{domain}:{port}");
            let now = std::time::Instant::now();
            let cached = self.dns_cache.load();
            if let Some(entry) = cached.get(&cache_key) {
                if entry.expires_at > now {
                    if let Some(resolved) = pick_resolved_addr(&entry.addrs) {
                        return Ok((resolved.ip().to_string(), resolved.port(), domain, protocol));
                    }
                    // 负缓存命中(上次解析失败):快速失败,不再挂满解析超时
                    return Err(pingora::Error::new_str("DNSResolveFailed"));
                }
            }
            drop(cached);

            // 显式超时:慢 DNS 不再无限挂起请求槽(系统 resolver 最坏阻塞
            // 到 OS 超时,数秒到数十秒不等)。
            let lookup = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::net::lookup_host((domain.as_str(), port)),
            )
            .await
            .map_err(|_| pingora::Error::new_str("DNSResolveTimedOut"))?
            .map_err(|_| pingora::Error::new_str("DNSResolveFailed"))?;
            let addrs: Vec<SocketAddr> = lookup.collect();

            // 写回缓存:解析成功但为空(域名存在无 A 记录)按失败负缓存处理,
            // 避免每请求重复空解析。超限时整体清空(静态配置集合,见常量注释)。
            let mut cache = self.dns_cache.load_full();
            if cache.len() >= DNS_CACHE_MAX_ENTRIES {
                cache = Arc::new(HashMap::new());
            }
            let entry = if addrs.is_empty() {
                Arc::new(HashMap::from([(
                    cache_key,
                    DnsCacheEntry {
                        addrs: Vec::new(),
                        expires_at: now + DNS_NEGATIVE_TTL,
                    },
                )]))
            } else {
                Arc::new(HashMap::from([(
                    cache_key,
                    DnsCacheEntry {
                        addrs: addrs.clone(),
                        expires_at: now + DNS_CACHE_TTL,
                    },
                )]))
            };
            // 与既有条目合并而非整体替换:并发解析同一/不同域名时互不覆盖。
            let mut merged: HashMap<String, DnsCacheEntry> = (*cache).clone();
            merged.extend((*entry).clone());
            drop(cache);
            self.dns_cache.store(Arc::new(merged));

            let resolved = if addrs.is_empty() {
                return Err(pingora::Error::new_str("DNSResolveFailed"));
            } else {
                pick_resolved_addr(&addrs).expect("非空地址列表必能取到轮换地址")
            };
            (resolved, domain)
        };

        Ok((
            socket_addr.ip().to_string(),
            socket_addr.port(),
            sni,
            protocol,
        ))
    }

    pub(crate) fn apply_peer_options(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        route: &Route,
    ) {
        let dynamic_config = self.base_config.load();
        let service_config = match &route.target {
            UpstreamTarget::LoadBalance { service_name, .. } => {
                dynamic_config.services.get(service_name)
            }
            _ => None,
        };
        let service_timeout = service_config.and_then(|s| s.timeout.as_ref());
        let route_timeout = route.timeout.as_ref();
        let is_ws = route.target.is_ws();

        if protocol == galax_config::UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        peer.options.connection_timeout = Some(resolve_connect_timeout(
            route_timeout,
            service_timeout,
            self.global_timeouts.connect,
        ));
        peer.options.read_timeout = Some(resolve_read_timeout(
            route_timeout,
            service_timeout,
            self.global_timeouts.read,
            is_ws,
        ));
        peer.options.write_timeout = Some(resolve_write_timeout(
            route_timeout,
            service_timeout,
            self.global_timeouts.write,
            is_ws,
        ));
        peer.options.idle_timeout = resolve_idle_timeout(
            route_timeout,
            service_timeout,
            self.global_timeouts.idle,
            is_ws,
        );
        peer.options.tcp_keepalive = resolve_tcp_keepalive(
            route_timeout,
            service_timeout,
            self.global_timeouts.tcp_keepalive_idle,
            self.global_timeouts.tcp_keepalive_interval,
            self.global_timeouts.tcp_keepalive_count,
        );
    }

    /// MCP upstream 路径的 peer 配置。
    ///
    /// 与 [`apply_peer_options`] 的差异(MCP 无 matched_route 所致):
    /// - 走「服务级 > 全局 > 默认」三级优先级解析(无路由级,MCP 无 matched_route);
    /// - `is_ws` 固定 `false`:MCP `tools/call` 转发的是 OpenAPI 定义的 REST HTTP 请求,
    ///   不会是 WebSocket,套用 HTTP 默认超时语义;
    /// - H2 ALPN 仍按协议设置(与正常路径一致)。
    fn apply_mcp_peer_options(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        service_timeout: Option<&TimeoutConfig>,
    ) {
        if protocol == galax_config::UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }
        peer.options.connection_timeout = Some(resolve_connect_timeout(
            None,
            service_timeout,
            self.global_timeouts.connect,
        ));
        peer.options.read_timeout = Some(resolve_read_timeout(
            None,
            service_timeout,
            self.global_timeouts.read,
            false,
        ));
        peer.options.write_timeout = Some(resolve_write_timeout(
            None,
            service_timeout,
            self.global_timeouts.write,
            false,
        ));
        peer.options.idle_timeout =
            resolve_idle_timeout(None, service_timeout, self.global_timeouts.idle, false);
        peer.options.tcp_keepalive = resolve_tcp_keepalive(
            None,
            service_timeout,
            self.global_timeouts.tcp_keepalive_idle,
            self.global_timeouts.tcp_keepalive_interval,
            self.global_timeouts.tcp_keepalive_count,
        );
    }
}
