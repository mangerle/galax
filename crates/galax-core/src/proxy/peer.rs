use galax_plugin::RequestInfo;
use std::net::SocketAddr;
use std::sync::Arc;

use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_lb::{CompiledBackendSet, LbNode, LbPolicy, ServiceLoadBalancer};
use galax_model::{TimeoutConfig, UpstreamProtocol, UpstreamTarget};
use galax_plugin::{PeerCandidateSelection, PeerCandidates, PluginPhase};

use super::ProxyCtx;

use super::proxy_err;
use super::timeout::{
    resolve_connect_timeout, resolve_idle_timeout, resolve_read_timeout, resolve_tcp_keepalive,
    resolve_write_timeout,
};
use crate::engine::{GatewayGeneration, ProxyEngine};

/// 零原子写快路径选点结果。
enum ActivePickResult {
    /// 无需过滤/重试，已完成单次选点。
    Picked((Arc<LbNode>, bool)),
    /// 需要插件过滤或失败节点排除，已提取不可变后端视图（释放对 LB 的借用）。
    NeedFilter(Arc<CompiledBackendSet>),
}

/// 将已选节点解析为可直接用于 Pingora 的 SocketAddr。
fn peer_socket_addr(node: &LbNode, is_tls: bool) -> pingora::Result<SocketAddr> {
    node.try_socket_addr(is_tls)
        .map_err(|_| pingora::Error::new_str(proxy_err::DNS_RESOLVE_FAILED))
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

impl ProxyEngine {
    /// 目标主机 IP 挑选与 HttpPeer 构建阶段。
    pub(crate) async fn handle_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        ctx.route_executor().upstream_peer(self, session, ctx).await
    }

    /// 为已命中普通 HTTP 负载均衡路由的请求选点。
    ///
    /// 直接从 `ctx.matched_entry` 读取服务名与槽位，避免调用方为规避借用冲突克隆 `Arc<RouteEntry>`。
    pub(crate) async fn select_matched_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        let (node, track_conns) = self.pick_lb_node_for_matched_route(session, ctx).await?;
        let (socket_addr, sni) = {
            let service_name = ctx
                .matched_entry
                .as_ref()
                .and_then(|entry| match &entry.route.target {
                    UpstreamTarget::LoadBalance { service_name, .. } => Some(service_name.as_str()),
                    _ => None,
                })
                .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
            let socket_addr = peer_socket_addr(&node, is_tls)?;
            debug!(
                "成功挑选微服务 [{}] 后端实例: {}",
                service_name, socket_addr
            );
            let sni = peer_sni(&node, service_name, is_tls);
            (socket_addr, sni)
        };
        let guard = if track_conns {
            Some(node.acquire_in_flight())
        } else {
            None
        };
        ctx.bind_target_instance(node.instance.clone(), guard);
        Ok((socket_addr, sni, protocol))
    }

    pub(crate) async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        let (node, track_conns) = self.pick_lb_node(session, ctx, service_name).await?;
        self.finalize_selected_peer(ctx, node, track_conns, service_name, is_tls, protocol)
    }

    /// 针对已命中路由的选点：优先通过 `ctx.active_lb()` 零原子写借用预绑定 LB，仅回退时异步懒加载。
    async fn pick_lb_node_for_matched_route(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let has_peer_filter = ctx
            .plugins()
            .is_some_and(|plugins| plugins.has_upstream_peer_filters());
        let has_failed_exclusions = !ctx.failed_instances().is_empty();

        // 快路径：直接借用 ctx.active_lb()，全程零 Arc::clone 与原子引用计数写
        if let Some(pick_result) =
            self.try_pick_from_active_lb(ctx, has_peer_filter || has_failed_exclusions)?
        {
            return match pick_result {
                ActivePickResult::Picked(result) => Ok(result),
                ActivePickResult::NeedFilter(compiled) => {
                    self.select_filtered_peer_from_compiled(session, ctx, &compiled)
                }
            };
        }

        // 慢路径：预绑定 LB 缺失或 watch 已关闭，提取服务名并异步解析写入 resolved_lb
        let service_name = ctx
            .matched_entry
            .as_ref()
            .and_then(|entry| match &entry.route.target {
                UpstreamTarget::LoadBalance { service_name, .. } => Some(service_name.clone()),
                _ => None,
            })
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
        self.pick_lb_node_slow(
            session,
            ctx,
            &service_name,
            has_peer_filter || has_failed_exclusions,
        )
        .await
    }

    /// 针对显式传入 `service_name` 的选点（如 MCP 数据面转发）。
    async fn pick_lb_node(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: &str,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let has_peer_filter = ctx
            .plugins()
            .is_some_and(|plugins| plugins.has_upstream_peer_filters());
        let has_failed_exclusions = !ctx.failed_instances().is_empty();
        self.pick_lb_node_slow(
            session,
            ctx,
            service_name,
            has_peer_filter || has_failed_exclusions,
        )
        .await
    }

    /// 尝试直接从已锚定代际槽位或已缓存 `resolved_lb` 零原子写完成选点或提取候选快照。
    fn try_pick_from_active_lb(
        &self,
        ctx: &ProxyCtx,
        need_filter: bool,
    ) -> pingora::Result<Option<ActivePickResult>> {
        let lb = match ctx.active_lb() {
            Some(lb) if !lb.is_watch_closed() => lb,
            _ => return Ok(None),
        };
        let policy = ctx
            .matched_entry
            .as_ref()
            .and_then(|entry| entry.payload.service_slot)
            .and_then(|slot| ctx.generation()?.service_policy_by_slot(slot))
            .map(|entry| entry.lb.policy)
            .unwrap_or_else(|| lb.policy());

        if need_filter {
            let compiled = lb.healthy_nodes_for_policy(policy);
            Ok(Some(ActivePickResult::NeedFilter(compiled)))
        } else {
            let picked = self.select_primary_peer(ctx, lb, policy)?;
            Ok(Some(ActivePickResult::Picked(picked)))
        }
    }

    /// 慢路径选点：先确保 `ctx.resolved_lb` 已绑定有效 LB，再按需过滤或直接选点。
    async fn pick_lb_node_slow(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: &str,
        need_filter: bool,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let policy = self.resolve_lb_binding(ctx, service_name).await?;
        if need_filter {
            let compiled = {
                let lb = ctx
                    .resolved_lb()
                    .ok_or_else(|| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
                lb.healthy_nodes_for_policy(policy)
            };
            self.select_filtered_peer_from_compiled(session, ctx, &compiled)
        } else {
            let lb = ctx
                .resolved_lb()
                .ok_or_else(|| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
            self.select_primary_peer(ctx, lb, policy)
        }
    }

    /// 组装最终上游目标并绑定在途连接守卫。
    fn finalize_selected_peer(
        &self,
        ctx: &mut ProxyCtx,
        node: Arc<LbNode>,
        track_conns: bool,
        service_name: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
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

    /// 解析并缓存当前请求应使用的负载均衡器与代际固定策略，供慢路径与无槽位路径（如 MCP）使用。
    async fn resolve_lb_binding(
        &self,
        ctx: &mut ProxyCtx,
        service_name: &str,
    ) -> pingora::Result<LbPolicy> {
        let service_slot = ctx
            .matched_entry
            .as_ref()
            .and_then(|entry| entry.payload.service_slot);
        let need_prebound = ctx.resolved_lb().is_none_or(|lb| lb.is_watch_closed());
        let (prebound_lb, policy) = {
            let fallback_guard;
            let state: &GatewayGeneration = match ctx.generation() {
                Some(snapshot) => snapshot,
                None => {
                    fallback_guard = self.state.load();
                    &fallback_guard
                }
            };
            match service_slot
                .and_then(|slot| state.service_policy_by_slot(slot))
                .or_else(|| state.service_policy_by_name(service_name))
            {
                Some(entry) => (
                    if need_prebound {
                        entry.lb.lb.as_ref().map(Arc::clone)
                    } else {
                        None
                    },
                    Some(entry.lb.policy),
                ),
                None => (None, None),
            }
        };
        if let Some(prebound) = prebound_lb
            && !prebound.is_watch_closed()
        {
            ctx.set_resolved_lb(prebound);
        }

        if ctx.resolved_lb().is_none_or(|lb| lb.is_watch_closed()) {
            let lb = self
                .lb_registry()
                .get_or_create_load_balancer(service_name)
                .await
                .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
            let resolved_policy = policy.unwrap_or_else(|| lb.policy());
            ctx.set_resolved_lb(lb);
            return Ok(resolved_policy);
        }

        Ok(policy.unwrap_or_else(|| ctx.resolved_lb().map(|lb| lb.policy()).unwrap_or_default()))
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

    /// 在插件候选过滤或失败节点排除存在时，基于已编译后端快照执行候选过滤与选点。
    fn select_filtered_peer_from_compiled(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        compiled: &CompiledBackendSet,
    ) -> pingora::Result<(Arc<LbNode>, bool)> {
        let candidates = self.build_peer_candidates(session, ctx, compiled)?;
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
            for entry in matched.payload.plugins.upstream_peer_filters.iter() {
                ctx.plugin.set_active_slot(entry.slot);
                if let Err(plugin_error) =
                    entry
                        .plugin
                        .upstream_peer_filter(session, &mut candidates, &mut ctx.plugin)
                {
                    if entry
                        .plugin
                        .error_policy(PluginPhase::UpstreamPeerFilter)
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

    /// MCP upstream 路径的 peer 配置。
    ///
    /// 与正常路径的差异(MCP 无 matched_route 所致):
    /// - 走「服务级 > 全局 > 默认」三级优先级解析(无路由级,MCP 无 matched_route);
    /// - `is_ws` 固定 `false`:MCP `tools/call` 转发的是 OpenAPI 定义的 REST HTTP 请求,
    ///   不会是 WebSocket,套用 HTTP 默认超时语义;
    /// - H2 ALPN 仍按协议设置(与正常路径一致)。
    pub(crate) fn apply_mcp_peer_options(
        &self,
        ctx: &ProxyCtx,
        peer: &mut HttpPeer,
        protocol: UpstreamProtocol,
        service_timeout: Option<&TimeoutConfig>,
    ) {
        self.apply_peer_timeouts(ctx, peer, protocol, None, service_timeout, false);
    }

    /// 统一的上游 peer 超时/ALPN 配置核心:按「路由级 > 服务级 > 全局 > 内置默认」
    /// 四级优先级解析全部超时项并写入 peer。
    fn apply_peer_timeouts(
        &self,
        ctx: &ProxyCtx,
        peer: &mut HttpPeer,
        protocol: UpstreamProtocol,
        route_timeout: Option<&TimeoutConfig>,
        service_timeout: Option<&TimeoutConfig>,
        is_ws: bool,
    ) {
        if protocol == UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        let fallback_guard;
        let global_timeouts = match ctx.generation() {
            Some(snapshot) => snapshot.global_timeouts(),
            None => {
                fallback_guard = self.state.load();
                fallback_guard.global_timeouts()
            }
        };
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
