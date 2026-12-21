use std::net::SocketAddr;
use std::sync::Arc;

use log::{debug, error};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_lb::{CompiledBackendSet, LbNode, LbPolicy, ServiceLoadBalancer};
use galax_model::{UpstreamProtocol, UpstreamTarget};
use galax_plugin::{PeerCandidateSelection, PeerCandidates, PluginPhase};

use super::ProxyCtx;

use super::ProxyErrorCode;
use crate::engine::{
    CompiledUpstream, GatewayGeneration, ProxyEngine, RouteTimeoutSlot, ServiceSlot,
};

/// 上游 [`HttpPeer`] 统一装配规格（供 HTTP/WebSocket 与 MCP 数据面共享）。
///
/// # 设计原理（Why）
/// 将 Peer 构建、四级超时策略应用、服务级上游 mTLS 凭据注入以及请求级读超时收紧收敛为
/// 单一装配管线，彻底消除 HTTP 与 MCP 两条转发链路各自手写 Peer 构造导致的能力漂移。
pub(crate) struct PeerBuildSpec<'a> {
    pub(crate) socket_addr: SocketAddr,
    pub(crate) sni_domain: String,
    pub(crate) is_tls: bool,
    pub(crate) is_ws: bool,
    pub(crate) protocol: UpstreamProtocol,
    /// 可选路由级自定义超时槽位（仅普通 HTTP 路由携带）。
    pub(crate) timeout_slot: Option<RouteTimeoutSlot>,
    /// 可选服务策略槽位（热路径 O(1) 切片索引）。
    pub(crate) service_slot: Option<ServiceSlot>,
    /// 无槽位时的服务名回退键（如 MCP 动态目标服务名）。
    pub(crate) service_name: Option<&'a str>,
}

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
        .map_err(|_| ProxyErrorCode::DnsResolveFailed.into_pingora_error())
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
        Self::wait_pending_retry_backoff(ctx).await;
        ctx.route_executor().upstream_peer(self, session, ctx).await
    }

    /// 若上一次重试写入了退避时长，则在重新选点建连前异步等待退避窗口。
    pub(crate) async fn wait_pending_retry_backoff(ctx: &mut ProxyCtx) {
        if let Some(backoff) = ctx.retry_mut_if_init().and_then(|r| r.take_backoff())
            && !backoff.is_zero()
        {
            tokio::time::sleep(backoff).await;
        }
    }

    /// 统一驱动已编译网络上游目标（HTTP/WS 与 gRPC 转码共享）的选点/解析与 [`HttpPeer`] 装配。
    ///
    /// # 设计原理（Why）
    /// 将 `CompiledUpstream::LoadBalance` / `Direct` 的选点、解析与 `assemble_http_peer` 收敛为
    /// 单一管线，避免 HTTP 代理与 gRPC 转码各自复制一份几乎相同的分支逻辑；
    /// `protocol_override` 允许 gRPC 转码强制覆盖为 `UpstreamProtocol::Http2`。
    pub(crate) async fn resolve_compiled_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        protocol_override: Option<UpstreamProtocol>,
        is_ws: bool,
    ) -> pingora::Result<Box<HttpPeer>> {
        let (upstream, timeout_slot) = {
            let matched = ctx
                .matched_entry
                .as_ref()
                .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
            let upstream = matched
                .payload
                .target
                .upstream()
                .cloned()
                .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
            (upstream, matched.payload.timeout_slot)
        };

        let (socket_addr, sni_domain, is_tls, protocol, service_slot) = match upstream {
            CompiledUpstream::LoadBalance {
                service_slot,
                is_tls,
                protocol,
            } => {
                let effective_proto = protocol_override.unwrap_or(protocol);
                let (addr, sni, proto) = self
                    .select_matched_lb_peer(session, ctx, is_tls, effective_proto)
                    .await?;
                (addr, sni, is_tls, proto, service_slot)
            }
            CompiledUpstream::Direct {
                target,
                is_tls,
                protocol,
            } => {
                let effective_proto = protocol_override.unwrap_or(protocol);
                let (addr, sni, proto) = self
                    .resolve_direct_peer_compiled(&target, is_tls, effective_proto)
                    .await?;
                (addr, sni, is_tls, proto, None)
            }
        };

        Ok(self.assemble_http_peer(
            ctx,
            PeerBuildSpec {
                socket_addr,
                sni_domain,
                is_tls,
                is_ws,
                protocol,
                timeout_slot,
                service_slot,
                service_name: None,
            },
        ))
    }

    /// 统一装配 [`HttpPeer`]：应用四级预计算超时、服务级上游 mTLS 凭据及请求级读超时收紧。
    pub(crate) fn assemble_http_peer(
        &self,
        ctx: &ProxyCtx,
        spec: PeerBuildSpec<'_>,
    ) -> Box<HttpPeer> {
        debug!(
            "构建连接 Peer: 地址={}, TLS={}, SNI={:?}, 协议={:?}",
            spec.socket_addr, spec.is_tls, spec.sni_domain, spec.protocol
        );
        let mut peer = HttpPeer::new(spec.socket_addr, spec.is_tls, spec.sni_domain);
        let fallback_guard;
        let state: &GatewayGeneration = match ctx.generation() {
            Some(snapshot) => snapshot,
            None => {
                fallback_guard = self.state.load();
                &fallback_guard
            }
        };
        let service_policy = spec
            .service_slot
            .and_then(|slot| state.service_policy_by_slot(slot))
            .or_else(|| {
                spec.service_name
                    .and_then(|name| state.service_policy_by_name(name))
            });
        let peer_policy = if let Some(timeout_slot) = spec.timeout_slot
            && let Some(compiled) = state.route_timeout_policy_by_slot(timeout_slot)
        {
            compiled.for_protocol(spec.protocol, spec.is_ws)
        } else if let Some(svc) = service_policy {
            svc.peer_policy_for(spec.protocol, spec.is_ws)
        } else {
            state
                .default_peer_policies()
                .for_protocol(spec.protocol, spec.is_ws)
        };
        peer_policy.apply_to(&mut peer);
        if spec.is_tls
            && let Some(svc) = service_policy
            && let Some(ref upstream_tls) = svc.upstream_tls
        {
            upstream_tls.apply_to(&mut peer);
        }
        // 仅允许请求级超时（如 gRPC grpc-timeout）向更短方向收紧读超时，防止外部请求绕过网关上限
        if let Some(override_read) = ctx.plugin.upstream_read_timeout() {
            peer.options.read_timeout = Some(match peer.options.read_timeout {
                Some(configured) => configured.min(override_read),
                None => override_read,
            });
        }
        Box::new(peer)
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
                .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
            let socket_addr = peer_socket_addr(&node, is_tls)?;
            debug!(
                "成功挑选微服务 [{}] 后端实例: {}",
                service_name, socket_addr
            );
            let sni = peer_sni(&node, service_name, is_tls);
            (socket_addr, sni)
        };
        ctx.bind_target_node(node, track_conns);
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
            .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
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
            .matched_service_policy()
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
                    .ok_or_else(|| ProxyErrorCode::LoadBalancerError.into_pingora_error())?;
                lb.healthy_nodes_for_policy(policy)
            };
            self.select_filtered_peer_from_compiled(session, ctx, &compiled)
        } else {
            let lb = ctx
                .resolved_lb()
                .ok_or_else(|| ProxyErrorCode::LoadBalancerError.into_pingora_error())?;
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

        ctx.bind_target_node(node, track_conns);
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
            .and_then(|entry| entry.payload.service_slot());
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
                        entry.lb.prebound().cloned()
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
                .map_err(|_| ProxyErrorCode::LoadBalancerError.into_pingora_error())?;
            // 懒加载成功后将 LB 写回当前代际的绑定单元，使同代际后续请求直接命中零原子写快路径
            {
                let fallback_guard;
                let state: &GatewayGeneration = match ctx.generation() {
                    Some(snapshot) => snapshot,
                    None => {
                        fallback_guard = self.state.load();
                        &fallback_guard
                    }
                };
                let entry = service_slot
                    .and_then(|slot| state.service_policy_by_slot(slot))
                    .or_else(|| state.service_policy_by_name(service_name));
                if let Some(entry) = entry {
                    entry.lb.bind(Arc::clone(&lb));
                }
            }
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
        let hash_key = ctx.client_ip_hash_bytes(&mut ip_buf);
        lb.select_primary_with_policy(policy, hash_key)
            .ok_or_else(|| ProxyErrorCode::NoAvailableInstance.into_pingora_error())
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
            return Err(ProxyErrorCode::NoAvailableInstance.into_pingora_error());
        }

        let mut ip_buf = [0u8; 16];
        let hash_key = ctx.client_ip_hash_bytes(&mut ip_buf);
        let picked = match candidates.into_selection(compiled.nodes.len()) {
            PeerCandidateSelection::Bitmask(mask) => compiled.choose_by_bitmask(mask, hash_key),
            PeerCandidateSelection::Indices(indices) => {
                compiled.choose_by_indices(&indices, hash_key)
            }
        }
        .ok_or_else(|| ProxyErrorCode::NoAvailableInstance.into_pingora_error())?;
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

        if let Some(res) = ctx.with_plugin_ctx(|plugins, plugin_ctx| {
            for (slot, plugin) in plugins.phase_plugins(PluginPhase::UpstreamPeerFilter) {
                plugin_ctx.set_active_slot(slot);
                if let Err(plugin_error) =
                    plugin.upstream_peer_filter(session, &mut candidates, plugin_ctx)
                {
                    if plugin
                        .error_policy(PluginPhase::UpstreamPeerFilter)
                        .should_abort()
                    {
                        error!(
                            "插件 [{}] 执行 upstream_peer_filter 失败，按 Fail-Closed 策略终止选点: {:?}",
                            plugin.name(),
                            plugin_error
                        );
                        return Err(
                            ProxyErrorCode::PluginUpstreamPeerFilterError.into_pingora_error(),
                        );
                    }
                    log::warn!(
                        "插件 [{}] 执行 upstream_peer_filter 失败，按 Fail-Open 策略跳过: {:?}",
                        plugin.name(),
                        plugin_error
                    );
                }
            }
            Ok(())
        }) {
            res?;
        }
        Ok(candidates)
    }
}
