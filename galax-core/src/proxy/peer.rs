use std::net::SocketAddr;
use std::sync::Arc;

use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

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

enum ResolvedLb<'a> {
    Borrowed(&'a ServiceLoadBalancer),
    Owned(Arc<ServiceLoadBalancer>),
}

impl std::ops::Deref for ResolvedLb<'_> {
    type Target = ServiceLoadBalancer;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(lb) => lb,
            Self::Owned(lb) => lb,
        }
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

    pub(crate) async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: &str,
        is_tls: bool,
        protocol: UpstreamProtocol,
    ) -> pingora::Result<(SocketAddr, String, UpstreamProtocol)> {
        let has_peer_filter = ctx
            .plugins()
            .is_some_and(|plugins| plugins.has_upstream_peer_filters());
        let has_failed_exclusions = !ctx.failed_instances().is_empty();

        let (node, track_conns) = if has_peer_filter || has_failed_exclusions {
            let (lb, policy) = self.resolve_lb_binding_owned(ctx, service_name).await?;
            self.select_filtered_peer(session, ctx, &lb, policy).await?
        } else {
            let (lb, policy) = self.resolve_lb_binding(ctx, service_name).await?;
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

    /// 解析当前请求应使用的负载均衡器和代际固定策略（预绑定路径零 `Arc` 引用计数写操作）。
    async fn resolve_lb_binding<'a>(
        &self,
        ctx: &'a ProxyCtx,
        service_name: &str,
    ) -> pingora::Result<(ResolvedLb<'a>, LbPolicy)> {
        if let Some(binding) = ctx.compiled_lb() {
            if let Some(prebound) = binding.lb.as_deref() {
                return Ok((ResolvedLb::Borrowed(prebound), binding.policy));
            }
            let lb = self
                .lb_registry()
                .get_or_create_load_balancer(service_name)
                .await
                .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
            return Ok((ResolvedLb::Owned(lb), binding.policy));
        }

        let lb = self
            .lb_registry()
            .get_or_create_load_balancer(service_name)
            .await
            .map_err(|_| pingora::Error::new_str(proxy_err::LOAD_BALANCER_ERROR))?;
        let policy = lb.policy();
        Ok((ResolvedLb::Owned(lb), policy))
    }

    /// 慢路径（带插件过滤或失败重试）获取拥有所有权的负载均衡器句柄，避免与 `ctx` 可变借用冲突。
    async fn resolve_lb_binding_owned(
        &self,
        ctx: &ProxyCtx,
        service_name: &str,
    ) -> pingora::Result<(Arc<ServiceLoadBalancer>, LbPolicy)> {
        match self.resolve_lb_binding(ctx, service_name).await? {
            (ResolvedLb::Borrowed(lb), policy) => {
                let owned = ctx
                    .compiled_lb()
                    .and_then(|b| b.lb.clone())
                    .unwrap_or_else(|| unreachable!("Borrowed 分支必来自已预绑定的 Arc"));
                let _ = lb;
                Ok((owned, policy))
            }
            (ResolvedLb::Owned(lb), policy) => Ok((lb, policy)),
        }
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
