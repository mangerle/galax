//! 数据面三态开放扩展契约：[`LocalRouteHandler`]、[`HybridRouteHandler`] 与
//! [`StreamCodecFactory`] / [`StreamCodecSession`]。
//!
//! # 设计原理（Why）
//! 将网关数据面抽象诚实收敛为三个开放维度，彻底取代闭集 `RouteExecutor` 与 `ProtocolState`：
//! 1. **纯本地终端（[`LocalRouteHandler`]）**：必在本地终结请求并返回 `Result<()>`，
//!    编译期保证永不回流到上游代理（如静态站点直出）；
//! 2. **混合协议托管（[`HybridRouteHandler`]）**：既可在本地短路响应（返回 `Ok(true)`），
//!    也可挂载 [`StreamCodecSession`] 后转入上游代理（返回 `Ok(false)`，如 MCP 协议）；
//! 3. **流式代理适配（[`StreamCodecFactory`] / [`StreamCodecSession`]）**：挂接在
//!    `CompiledTarget::Proxy` 或由混合处理器动态挂载的可选流式编解码器（gRPC 转码、MCP 数据面等）；
//!    普通 HTTP/WebSocket 路由为 `None`，保持零虚表、零堆分配的满血热路径。
//!
//! 所有 [`StreamCodecSession`] 回调仅接收 `&mut RequestState` 而非 `&mut ProxyCtx`，
//! 与 `ProxyCtx::stream_codec` 字段天然分片并行借用，彻底消灭 `take / restore` 异步取消隐患。

use std::any::Any;
use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use bytes::Bytes;
use galax_plugin::BodyMemoryBudget;
use http::HeaderMap;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use super::RequestState;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use crate::metrics::GatewayMetrics;

/// 网关纯本地终端处理器抽象（编译期保证必在本地终结，永不回流到上游代理）。
#[async_trait]
pub(crate) trait LocalRouteHandler: Send + Sync {
    /// 是否保留客户端原始 Session URI（跳过网关内置 `strip_prefix` / `strip_index` 改写）。
    fn preserves_session_uri(&self) -> bool {
        false
    }

    /// 路由匹配后是否需要锚定同代际 `GatewayGeneration`（如静态站点运行视图解析）。
    fn needs_generation_anchor(&self) -> bool {
        false
    }

    /// 路由匹配后进入本地托管前的生命周期初始化（如本地流式处理器进入 `LocalStreaming`）。
    fn on_route_matched(&self, _ctx: &mut RequestState) {}

    /// 在前置插件链放行后完整接管并终结请求。
    async fn handle(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()>;
}

/// 网关混合协议处理器抽象（允许控制面本地短路，或挂载 [`StreamCodecSession`] 转入上游代理）。
#[async_trait]
pub(crate) trait HybridRouteHandler: Send + Sync {
    /// 是否保留客户端原始 Session URI（跳过网关内置 `strip_prefix` / `strip_index` 改写）。
    fn preserves_session_uri(&self) -> bool {
        false
    }

    /// 路由匹配后是否需要锚定同代际 `GatewayGeneration`。
    fn needs_generation_anchor(&self) -> bool {
        false
    }

    /// 在前置插件链放行后接管请求：
    /// - 返回 `Ok(true)` 表示已本地完整响应并短路（不进入上游转发）；
    /// - 返回 `Ok(false)` 表示需要继续转入 Pingora 上游代理（可提前挂载 [`StreamCodecSession`]）。
    async fn handle(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool>;
}

/// 流式代理协议会话工厂（挂接在 `CompiledTarget::Proxy` 上，按请求创建会话）。
pub(crate) trait StreamCodecFactory: Send + Sync {
    /// 供增量路由重建期按具体类型比对底层编译绑定是否发生热更新。
    fn as_any(&self) -> &dyn Any;

    /// 判断两个工厂是否绑定同一不可变协议编译产物（默认按指针相等）。
    fn same_binding(&self, other: &dyn StreamCodecFactory) -> bool;

    /// 根据当前请求头创建单笔请求的流式协议会话；返回 `None` 表示路径参数不匹配。
    fn start_session(
        &self,
        req: &RequestHeader,
        body_budget: BodyMemoryBudget,
    ) -> Option<Box<dyn StreamCodecSession>>;
}

/// 流式协议请求体分块钩子的同步优先返回值。
///
/// # 设计原理（Why）
/// 多数中间分块缓冲（gRPC `Buffering`）与全同步协议变换（MCP）无需挂起 `.await`；
/// 采用与插件框架一致的 `Ready / Pending` 枚举后，同步分块路径彻底消除每块 `Box::pin` 堆分配。
pub(crate) enum CodecBodyOutput<'a> {
    Ready(pingora::Result<()>),
    Pending(Pin<Box<dyn Future<Output = pingora::Result<()>> + Send + 'a>>),
}

impl CodecBodyOutput<'_> {
    #[inline]
    pub(crate) async fn resolve(self) -> pingora::Result<()> {
        match self {
            Self::Ready(res) => res,
            Self::Pending(fut) => fut.await,
        }
    }
}

/// 单笔流式代理请求的协议编解码会话（挂在 `ProxyCtx::stream_codec`，与 `RequestState` 分片并行借用）。
#[async_trait]
pub(crate) trait StreamCodecSession: Send + Sync {
    /// 覆盖当前请求的目标服务名（用于访问日志、错误响应与 Span 采集）。
    fn target_service_override(&self) -> Option<&str> {
        None
    }

    /// 上游 `HttpPeer` 选点与装配；返回 `None` 表示沿用默认 `CompiledUpstream` 管线。
    async fn upstream_peer(
        &mut self,
        _engine: &ProxyEngine,
        _session: &mut Session,
        _ctx: &mut RequestState,
    ) -> Option<pingora::Result<Box<HttpPeer>>> {
        None
    }

    /// 下游请求体流式变换（在通用 `run_request_body_stage` 之后执行，同步优先零装箱）。
    fn on_request_body<'a>(
        &'a mut self,
        _metrics: &'a GatewayMetrics,
        _session: &'a mut Session,
        _ctx: &'a mut RequestState,
        _body: &'a mut Option<Bytes>,
        _end_of_stream: bool,
    ) -> CodecBodyOutput<'a> {
        CodecBodyOutput::Ready(Ok(()))
    }

    /// 发往上游前的请求头改写。
    fn on_upstream_request(&mut self, _upstream_request: &mut RequestHeader) {}

    /// 收到上游响应头后的协议级改写。
    fn on_response_header(
        &mut self,
        _ctx: &mut RequestState,
        _upstream_response: &mut ResponseHeader,
    ) {
    }

    /// 上游响应体流式变换。
    ///
    /// 返回 `true` 表示继续执行通用 HTTP `response_body_filter` 插件链；
    /// 返回 `false` 表示已由协议层完整接管响应体输出（如 MCP JSON-RPC / SSE 组装）。
    fn on_response_body(
        &mut self,
        _engine: &ProxyEngine,
        _ctx: &mut RequestState,
        _body: &mut Option<Bytes>,
        _end_of_stream: bool,
    ) -> bool {
        true
    }

    /// 上游 HTTP/2 响应 Trailers 过滤（如 gRPC 流尾 `grpc-status`）。
    fn on_response_trailers(
        &mut self,
        _ctx: &mut RequestState,
        _upstream_trailers: &HeaderMap,
    ) -> Option<Bytes> {
        None
    }

    /// 上游代理失败时的协议专属错误响应写回；返回 `Ok(true)` 表示已由协议层写回。
    async fn on_proxy_error(
        &mut self,
        _engine: &ProxyEngine,
        _session: &mut Session,
        _ctx: &mut RequestState,
        _err_msg: &str,
        _responded: bool,
    ) -> pingora::Result<bool> {
        Ok(false)
    }
}
