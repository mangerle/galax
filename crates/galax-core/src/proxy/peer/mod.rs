//! 上游节点挑选与 [`HttpPeer`] 统一装配入口。
//!
//! 按职责拆分为：
//! - 本模块：[`PeerBuildSpec`]、单点代际视图 [`ProxyEngine::with_generation`]、
//!   编译上游分流与 [`HttpPeer`] 超时/mTLS 装配；
//! - [`select`]：负载均衡快/慢路径选点、LB 预绑定回写与 `upstream_peer_filter` 插件过滤。

mod select;

use std::net::SocketAddr;

use log::debug;
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_model::UpstreamProtocol;

use super::{ProxyCtx, ProxyErrorCode, RequestState};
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

impl ProxyEngine {
    /// 在当前请求的锚定代际（或兜底全局代际）视图中执行只读闭包，
    /// 统一收敛 `fallback_guard = self.state.load()` 样板。
    #[inline]
    pub(super) fn with_generation<R>(
        &self,
        ctx: &RequestState,
        f: impl FnOnce(&GatewayGeneration) -> R,
    ) -> R {
        match ctx.generation() {
            Some(snapshot) => f(snapshot),
            None => {
                let guard = self.state.load();
                f(&guard)
            }
        }
    }

    /// 目标主机 IP 挑选与 HttpPeer 构建阶段。
    pub(crate) async fn handle_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        Self::wait_pending_retry_backoff(ctx).await;
        self.dispatch_upstream_peer(session, ctx).await
    }

    /// 若上一次重试写入了退避时长，则在重新选点建连前异步等待退避窗口。
    pub(crate) async fn wait_pending_retry_backoff(ctx: &mut RequestState) {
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
        ctx: &mut RequestState,
        protocol_override: Option<UpstreamProtocol>,
        is_ws: bool,
    ) -> pingora::Result<Box<HttpPeer>> {
        let timeout_slot = ctx
            .matched_entry
            .as_ref()
            .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?
            .payload
            .timeout_slot;

        // 按借用区分 `LoadBalance`（全 Copy 字段）与 `Direct`（直接借用 `&CompiledDirectTarget`
        // 解析，无需 `&mut ctx`），彻底消除直连域名路由的每请求 2 次 `Arc::clone` 原子写。
        let lb_params = {
            let matched = ctx
                .matched_entry
                .as_ref()
                .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
            match matched
                .payload
                .target
                .upstream()
                .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?
            {
                CompiledUpstream::LoadBalance {
                    service_slot,
                    is_tls,
                    protocol,
                } => Some((*service_slot, *is_tls, *protocol)),
                CompiledUpstream::Direct {
                    target,
                    is_tls,
                    protocol,
                } => {
                    let effective_proto = protocol_override.unwrap_or(*protocol);
                    let (addr, sni, proto) = self
                        .resolve_direct_peer_compiled(target, *is_tls, effective_proto)
                        .await?;
                    return Ok(self.assemble_http_peer(
                        ctx,
                        PeerBuildSpec {
                            socket_addr: addr,
                            sni_domain: sni,
                            is_tls: *is_tls,
                            is_ws,
                            protocol: proto,
                            timeout_slot,
                            service_slot: None,
                            service_name: None,
                        },
                    ));
                }
            }
        };

        let (service_slot, is_tls, protocol) =
            lb_params.ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
        let effective_proto = protocol_override.unwrap_or(protocol);
        let (socket_addr, sni_domain, protocol) = self
            .select_matched_lb_peer(session, ctx, is_tls, effective_proto)
            .await?;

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
        ctx: &RequestState,
        spec: PeerBuildSpec<'_>,
    ) -> Box<HttpPeer> {
        debug!(
            "构建连接 Peer: 地址={}, TLS={}, SNI={:?}, 协议={:?}",
            spec.socket_addr, spec.is_tls, spec.sni_domain, spec.protocol
        );
        let mut peer = HttpPeer::new(spec.socket_addr, spec.is_tls, spec.sni_domain);
        self.with_generation(ctx, |state| {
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
        });
        // 仅允许请求级超时（如 gRPC grpc-timeout）向更短方向收紧读超时，防止外部请求绕过网关上限
        if let Some(override_read) = ctx.plugin.upstream_read_timeout() {
            peer.options.read_timeout = Some(match peer.options.read_timeout {
                Some(configured) => configured.min(override_read),
                None => override_read,
            });
        }
        Box::new(peer)
    }
}
