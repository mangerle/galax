//! 扩展协议状态（MCP / gRPC 自动转码）与 Tap 实时耗时诊断访问器。
//!
//! # 设计原理（Why）
//! 将冷路径扩展协议状态机（[`ProtocolState`]）与 Tap 诊断打点方法从 `ProxyCtx` 主模块剥离，
//! 使 `ctx/mod.rs` 聚焦于核心请求元数据、代际锚定与负载均衡绑定，降低单文件认知负担。

use std::sync::Arc;
use std::time::Instant;

use galax_mcp::{EndpointMatch, McpGatewaySnapshot};

use super::ProxyCtx;
use crate::grpc_transcode::GrpcTranscodeCtx;
use crate::mcp::McpCtx;
use crate::tap::TapProfiler;

/// 互斥的扩展协议请求状态（编译期排除 MCP 与 gRPC 转码状态同时存在，并压缩 `ColdCtx` 体积）。
#[derive(Default)]
pub(crate) enum ProtocolState {
    /// 普通 HTTP / WebSocket / 静态站点请求（无需扩展协议状态）
    #[default]
    None,
    /// MCP 控制面/数据面请求状态与路由阶段同代际预匹配句柄
    Mcp {
        ctx: Option<Box<McpCtx>>,
        dispatch: Option<(Arc<McpGatewaySnapshot>, EndpointMatch)>,
    },
    /// HTTP/JSON ↔ gRPC 自动转码请求状态
    GrpcTranscode(Box<GrpcTranscodeCtx>),
}

impl ProxyCtx {
    #[inline]
    pub fn mcp_ctx(&self) -> Option<&McpCtx> {
        match self.cold.as_deref().map(|c| &c.protocol) {
            Some(ProtocolState::Mcp { ctx, .. }) => ctx.as_deref(),
            _ => None,
        }
    }

    #[inline]
    pub fn mcp_ctx_mut(&mut self) -> Option<&mut McpCtx> {
        match self.cold.as_deref_mut().map(|c| &mut c.protocol) {
            Some(ProtocolState::Mcp { ctx, .. }) => ctx.as_deref_mut(),
            _ => None,
        }
    }

    pub fn set_mcp_ctx(&mut self, state: McpCtx) {
        let protocol = &mut self.cold.get_or_insert_with(Default::default).protocol;
        match protocol {
            ProtocolState::Mcp { ctx, .. } => *ctx = Some(Box::new(state)),
            _ => {
                *protocol = ProtocolState::Mcp {
                    ctx: Some(Box::new(state)),
                    dispatch: None,
                };
            }
        }
    }

    pub fn set_mcp_dispatch(&mut self, snapshot: Arc<McpGatewaySnapshot>, endpoint: EndpointMatch) {
        let protocol = &mut self.cold.get_or_insert_with(Default::default).protocol;
        match protocol {
            ProtocolState::Mcp { dispatch, .. } => *dispatch = Some((snapshot, endpoint)),
            _ => {
                *protocol = ProtocolState::Mcp {
                    ctx: None,
                    dispatch: Some((snapshot, endpoint)),
                };
            }
        }
    }

    pub fn take_mcp_dispatch(&mut self) -> Option<(Arc<McpGatewaySnapshot>, EndpointMatch)> {
        match self.cold.as_deref_mut().map(|c| &mut c.protocol) {
            Some(ProtocolState::Mcp { dispatch, .. }) => dispatch.take(),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn set_grpc_transcode(&mut self, state: GrpcTranscodeCtx) {
        self.cold.get_or_insert_with(Default::default).protocol =
            ProtocolState::GrpcTranscode(Box::new(state));
    }

    #[inline]
    pub(crate) fn grpc_transcode(&self) -> Option<&GrpcTranscodeCtx> {
        match self.cold.as_deref().map(|c| &c.protocol) {
            Some(ProtocolState::GrpcTranscode(state)) => Some(state),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn grpc_transcode_mut(&mut self) -> Option<&mut GrpcTranscodeCtx> {
        match self.cold.as_deref_mut().map(|c| &mut c.protocol) {
            Some(ProtocolState::GrpcTranscode(state)) => Some(state),
            _ => None,
        }
    }

    /// 激活当前请求的 Tap 微秒级耗时瀑布采集器（仅在有活跃 Tap 订阅时调用）。
    #[inline]
    pub(crate) fn enable_tap_profiler(&mut self) {
        self.cold.get_or_insert_with(Default::default).tap_profiler = Some(TapProfiler::default());
    }

    /// 可变借用当前请求的 Tap 采集器（无订阅时为 `None`）。
    #[inline]
    pub(crate) fn tap_profiler_mut(&mut self) -> Option<&mut TapProfiler> {
        self.cold.as_mut().and_then(|c| c.tap_profiler.as_mut())
    }

    /// 取出当前请求的 Tap 采集器（用于 `logging` 阶段零克隆构造 `TapEvent`）。
    #[inline]
    pub(crate) fn take_tap_profiler(&mut self) -> Option<TapProfiler> {
        self.cold.as_mut().and_then(|c| c.tap_profiler.take())
    }

    /// 单点 Tap 打点：开始路由匹配计时（无订阅时零 `Instant::now()` 开销）。
    #[inline]
    pub(crate) fn tap_start_route_match(&mut self) -> Option<Instant> {
        self.tap_profiler_mut().map(|_| Instant::now())
    }

    /// 单点 Tap 打点：结束路由匹配计时。
    #[inline]
    pub(crate) fn tap_finish_route_match(&mut self, started: Option<Instant>) {
        if let (Some(t0), Some(profiler)) = (started, self.tap_profiler_mut()) {
            profiler.finish_route_match(t0);
        }
    }

    /// 单点 Tap 打点：标记开始连接上游。
    #[inline]
    pub(crate) fn tap_mark_upstream_connect_start(&mut self) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_connect_start();
        }
    }

    /// 单点 Tap 打点：标记上游连接就绪。
    #[inline]
    pub(crate) fn tap_mark_upstream_connected(&mut self, reused: bool) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_connected(reused);
        }
    }

    /// 单点 Tap 打点：标记上游响应首字节到达。
    #[inline]
    pub(crate) fn tap_mark_upstream_first_byte(&mut self) {
        if let Some(profiler) = self.tap_profiler_mut() {
            profiler.mark_upstream_first_byte();
        }
    }
}
