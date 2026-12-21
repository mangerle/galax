//! 网关核心数据面代理上下文（实现 Pingora `ProxyHttp::CTX`）。

mod core_request;
mod lifecycle;

use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use galax_lb::{InFlightGuard, LbNode, ServiceLoadBalancer};
use galax_mcp::{EndpointMatch, McpGatewaySnapshot};
use galax_model::{ServiceInstance, UpstreamTarget};
use galax_plugin::{
    ClientIpDisplay, CompiledPluginPipeline, PluginCtx, PluginState, RequestCoreView,
};
use galax_router::{Route, RouteEntry};

use super::retry::{CompiledRetryPolicy, RetryState};
use crate::engine::{CompiledRoute, GatewayGeneration, RouteExecutor, ServiceRuntimePolicy};
use crate::grpc_transcode::GrpcTranscodeCtx;
use crate::mcp::McpCtx;
use crate::tap::TapProfiler;
use crate::tracing_ctx::TraceContext;

pub(crate) use core_request::CoreRequest;
pub(crate) use lifecycle::{LocalStaticPhase, RequestLifecycle};

/// 请求体插件链执行进度，防止 MCP 控制面预读与转发阶段重复执行同一链路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RequestBodyStage {
    /// 尚未执行
    #[default]
    Pending,
    /// 已执行（成功、短路或 Fail-Closed 失败均视为已完成）
    Applied,
}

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

/// 网关代理单一冷路径扩展状态（仅在连接重试、扩展协议、路径改写或非标准 XFF IP 时按需堆分配，
/// 彻底消除 `ProxyCtx` 与 `CoreRequest` 双重冷盒堆分配）。
#[derive(Default)]
pub struct ColdCtx {
    /// 非标准 IP 格式的 `X-Forwarded-For` 回落原始文本
    pub client_ip_raw: Option<String>,
    /// 路由内置 URI 改写前的原始路径
    pub original_path: Option<String>,
    /// 内聚的重试状态机（重试计数 + 排除实例列表 + 互斥跨钩子重试阶段）
    pub retry: RetryState,
    /// 互斥的扩展协议状态（MCP / gRPC 自动转码）
    pub(crate) protocol: ProtocolState,
    /// 仅在有活跃 `galaxctl tap` 订阅时激活的微秒级耗时瀑布采集器。
    pub(crate) tap_profiler: Option<TapProfiler>,
}

/// 网关核心数据面代理上下文（实现 Pingora `ProxyHttp::CTX`）。
///
/// 通过单字段 `matched_entry: Option<Arc<RouteEntry<CompiledRoute>>>` 统一持有路由定义、
/// 编译期插件流水线、Peer 策略与 LB 句柄，将每次请求的 5 次 `Arc::clone` 合并为 1 次；
/// 不持有 `Arc<GatewayMetrics>`（各钩子直接访问 `ProxyEngine::resources.metrics`），
/// 彻底消除每请求创建/销毁时多核争抢同一指标 `Arc` 引用计数缓存行的伪共享开销。
pub struct ProxyCtx {
    /// 核心引擎拥有的请求元数据
    pub(crate) core: CoreRequest,
    /// 插件请求级私有运行状态
    pub(crate) plugin: PluginState,
    /// 匹配到的编译期路由节点（单次 Arc 持有 Route + Plugins + DirectTarget + 槽位索引）
    pub matched_entry: Option<Arc<RouteEntry<CompiledRoute>>>,
    /// 请求入口阶段捕获的权威运行代际快照，供后续 `upstream_peer` 与超时期全程免重加载复用
    pub(crate) generation: Option<Arc<GatewayGeneration>>,
    /// 强类型在途连接数 RAII 守卫：随重试替换或上下文析构自动归还 `active_conns`
    in_flight_guard: Option<InFlightGuard>,
    /// 上游连接是否来自连接池复用
    pub upstream_reused: Option<bool>,
    /// 请求生命周期显式状态机
    lifecycle: RequestLifecycle,
    /// 请求体插件链执行进度（MCP 转发防重入）
    request_body_stage: RequestBodyStage,
    /// 本请求已解析的负载均衡器句柄（供重试、被动健康检查与日志阶段复用）
    resolved_lb: Option<Arc<ServiceLoadBalancer>>,
    /// W3C `traceparent` 分布式链路追踪上下文（直接内联避免开启追踪时击穿 `ColdCtx` 零堆分配设计）
    trace_ctx: Option<TraceContext>,
    /// 单一冷路径扩展上下文
    pub(crate) cold: Option<Box<ColdCtx>>,
}

impl Default for ProxyCtx {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyCtx {
    /// 创建零堆分配的初始请求上下文。
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            core: CoreRequest::default(),
            plugin: PluginState::default(),
            matched_entry: None,
            generation: None,
            in_flight_guard: None,
            upstream_reused: None,
            lifecycle: RequestLifecycle::Routing,
            request_body_stage: RequestBodyStage::Pending,
            resolved_lb: None,
            trace_ctx: None,
            cold: None,
        }
    }
}

impl ProxyCtx {
    #[inline]
    pub fn route(&self) -> Option<&Arc<Route>> {
        self.matched_entry.as_ref().map(|e| &e.route)
    }

    #[inline]
    pub(crate) fn request_body_filters_applied(&self) -> bool {
        matches!(self.request_body_stage, RequestBodyStage::Applied)
    }

    #[inline]
    pub(crate) fn mark_request_body_filters_applied(&mut self) {
        self.request_body_stage = RequestBodyStage::Applied;
    }

    #[inline]
    pub(crate) fn lifecycle(&self) -> &RequestLifecycle {
        &self.lifecycle
    }

    #[inline]
    pub(crate) fn begin_executor(&mut self, executor: RouteExecutor) {
        self.lifecycle = RequestLifecycle::for_executor(executor);
    }

    pub(crate) fn mark_short_circuit(
        &mut self,
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
    ) {
        self.lifecycle = RequestLifecycle::short_circuited(status, source, reason, false);
    }

    pub(crate) fn mark_response_body_truncated(
        &mut self,
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
    ) {
        self.lifecycle = RequestLifecycle::short_circuited(status, source, reason, true);
    }

    #[inline]
    pub(crate) fn mark_mcp_control(&mut self, status: u16, long_connection: bool) {
        self.lifecycle = RequestLifecycle::McpControl {
            status,
            long_connection,
        };
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn is_short_circuited(&self) -> bool {
        self.lifecycle.is_short_circuited()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn short_circuit_status(&self) -> Option<u16> {
        self.lifecycle.short_circuit_status()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn is_local_response_committed(&self) -> bool {
        self.lifecycle.is_local_response_committed()
    }

    #[inline]
    pub(crate) fn is_gateway_local_response(&self) -> bool {
        self.lifecycle.is_gateway_local_response()
    }

    #[inline]
    pub(crate) fn short_circuit_plugin(&self) -> Option<&'static str> {
        self.lifecycle.short_circuit_plugin()
    }

    #[inline]
    pub(crate) fn short_circuit_reason(&self) -> Option<&str> {
        self.lifecycle.short_circuit_reason()
    }

    /// 返回最终响应状态码：短路/MCP 控制面读取状态机，其余回退上游状态码。
    #[inline]
    pub(crate) fn final_status(&self) -> u16 {
        self.lifecycle
            .short_circuit_status()
            .unwrap_or_else(|| self.core.upstream_status.unwrap_or(502))
    }

    #[inline]
    pub(crate) fn mark_local_static_committed(&mut self) {
        self.lifecycle.mark_local_static_committed();
    }

    #[inline]
    pub(crate) fn mark_local_response_stream_failed(&mut self) {
        self.lifecycle = RequestLifecycle::StreamAborted;
    }

    #[inline]
    pub(crate) fn is_stream_aborted(&self) -> bool {
        self.lifecycle.is_stream_aborted()
    }

    #[inline]
    pub(crate) fn ws_active_counted(&self) -> bool {
        self.lifecycle.ws_active_counted()
    }

    #[inline]
    pub(crate) fn mark_ws_active_counted(&mut self) {
        self.lifecycle.mark_ws_active_counted();
    }

    #[inline]
    pub(crate) fn is_long_connection(&self) -> bool {
        self.lifecycle.is_long_connection()
    }

    #[inline]
    pub(crate) fn mark_long_connection(&mut self) {
        self.lifecycle.mark_long_connection();
    }

    #[inline]
    pub(crate) fn suppress_proxy_error_log(&self) -> bool {
        self.lifecycle.suppress_proxy_error_log()
    }

    /// 构造当前请求的插件只读视图（基于核心元数据、冷路径扩展与已锚定路由）。
    #[inline]
    pub(crate) fn build_view<'a>(
        core: &'a CoreRequest,
        matched_entry: Option<&'a Arc<RouteEntry<CompiledRoute>>>,
        cold: Option<&'a ColdCtx>,
    ) -> RequestCoreView<'a> {
        core.build_view(matched_entry, cold)
    }

    /// 在已匹配路由时以拆分借用构造 [`PluginCtx`] 并执行同步回调，
    /// 统一收敛各生命周期阶段的字段拆解样板。
    #[inline]
    pub(crate) fn with_plugin_ctx<R>(
        &mut self,
        f: impl FnOnce(&CompiledPluginPipeline, &mut PluginCtx<'_>) -> R,
    ) -> Option<R> {
        let Self {
            core,
            plugin,
            matched_entry,
            cold,
            ..
        } = self;
        let matched = matched_entry.as_ref()?;
        let mut plugin_ctx =
            PluginCtx::new(core.build_view(Some(matched), cold.as_deref()), plugin);
        Some(f(&matched.payload.plugins, &mut plugin_ctx))
    }

    #[inline]
    pub(crate) fn request_start(&self) -> Option<Instant> {
        self.core.request_start
    }

    #[inline]
    pub(crate) fn mark_request_start(&mut self, at: Instant) {
        self.core.request_start = Some(at);
    }

    #[inline]
    pub(crate) fn upstream_start(&self) -> Option<Instant> {
        self.core.upstream_start
    }

    #[inline]
    pub(crate) fn mark_upstream_start(&mut self, at: Instant) {
        self.core.upstream_start.get_or_insert(at);
    }

    #[inline]
    pub(crate) fn upstream_status(&self) -> Option<u16> {
        self.core.upstream_status
    }

    #[inline]
    pub(crate) fn set_upstream_status(&mut self, status: u16) {
        self.core.upstream_status = Some(status);
    }

    #[inline]
    pub(crate) fn target_instance(&self) -> Option<&ServiceInstance> {
        self.core.target_instance.as_deref()
    }

    #[inline]
    pub(crate) fn take_target_instance(&mut self) -> Option<Arc<ServiceInstance>> {
        self.core.target_instance.take()
    }

    #[inline]
    pub(crate) fn is_websocket(&self) -> bool {
        self.matched_entry
            .as_ref()
            .is_some_and(|entry| entry.route.target.is_ws())
    }

    #[inline]
    pub(crate) fn set_request_id(&mut self, id: String) {
        self.core.set_request_id(id);
    }

    pub(crate) fn ensure_request_id(&mut self) -> &str {
        self.core.ensure_request_id()
    }

    #[inline]
    pub(crate) fn request_id_str(&self) -> &str {
        self.core.request_id_str()
    }

    #[inline]
    pub(crate) fn set_direct_client_ip(&mut self, ip: IpAddr) {
        self.core.direct_client_ip = Some(ip);
        self.core.client_ip_addr = Some(ip);
    }

    #[inline]
    pub(crate) fn set_client_ip_addr(&mut self, ip: IpAddr) {
        self.core.client_ip_addr = Some(ip);
    }

    #[inline]
    pub(crate) fn set_client_ip_raw(&mut self, raw: String) {
        self.cold.get_or_insert_with(Default::default).client_ip_raw = Some(raw);
    }

    #[inline]
    pub(crate) fn client_ip_display(&self) -> ClientIpDisplay<'_> {
        self.core.client_ip_display(self.cold.as_deref())
    }

    pub(crate) fn client_ip_hash_bytes<'a>(&'a self, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
        self.core.client_ip_hash_bytes(self.cold.as_deref(), buf)
    }

    #[inline]
    pub(crate) fn set_original_path(&mut self, original_path: String) {
        self.cold.get_or_insert_with(Default::default).original_path = Some(original_path);
    }

    #[inline]
    pub(crate) fn set_generation(&mut self, generation: Arc<GatewayGeneration>) {
        self.generation = Some(generation);
    }

    #[inline]
    pub(crate) fn generation(&self) -> Option<&GatewayGeneration> {
        self.generation.as_deref()
    }

    /// 返回编译期固化的协议执行器；未命中路由时按普通 HTTP 执行。
    #[inline]
    pub fn route_executor(&self) -> RouteExecutor {
        self.matched_entry
            .as_ref()
            .map(|entry| entry.payload.executor)
            .unwrap_or(RouteExecutor::Http)
    }

    #[inline]
    pub fn plugins(&self) -> Option<&Arc<CompiledPluginPipeline>> {
        self.matched_entry.as_ref().map(|e| &e.payload.plugins)
    }

    #[inline]
    pub fn resolved_lb(&self) -> Option<&Arc<ServiceLoadBalancer>> {
        self.resolved_lb.as_ref()
    }

    #[inline]
    pub fn set_resolved_lb(&mut self, lb: Arc<ServiceLoadBalancer>) {
        self.resolved_lb = Some(lb);
    }

    /// 在已锚定的同一代际快照下按强类型 [`crate::engine::ServiceSlot`] 解析当前路由的服务策略。
    #[inline]
    pub(crate) fn matched_service_policy(&self) -> Option<&ServiceRuntimePolicy> {
        let slot = self.matched_entry.as_ref()?.payload.service_slot?;
        self.generation.as_deref()?.service_policy_by_slot(slot)
    }

    /// 获取当前请求生效的负载均衡器只读引用。
    ///
    /// # 设计原理（Why）
    /// 常规热路径下，请求已在路由阶段锚定 `generation` 与 `matched_entry.payload.service_slot`，
    /// 直接通过同代际访问器借用 `&ServiceLoadBalancer` 可彻底消除每请求 `Arc::clone/drop`
    /// 引发的多核原子引用计数缓存行乒乓；仅在懒加载回退、watch 已关闭或无槽位（如 MCP）
    /// 时才回落读取 `resolved_lb`。
    #[inline]
    pub fn active_lb(&self) -> Option<&ServiceLoadBalancer> {
        if let Some(lb) = self.resolved_lb.as_deref() {
            return Some(lb);
        }
        let lb = self.matched_service_policy()?.lb.lb.get()?;
        Some(lb.as_ref())
    }

    #[inline]
    pub fn upstream_retry_count(&self) -> u8 {
        self.cold.as_deref().map_or(0, |c| c.retry.retry_count())
    }

    #[inline]
    pub fn failed_instances(&self) -> &[String] {
        self.cold
            .as_deref()
            .map(|c| c.retry.failed_instances())
            .unwrap_or(&[])
    }

    /// 按需获取可变重试状态机（首次访问时惰性分配 `ColdCtx`）。
    #[inline]
    pub(crate) fn retry_mut(&mut self) -> &mut RetryState {
        &mut self.cold.get_or_insert_with(Default::default).retry
    }

    /// 仅在 `ColdCtx` 已分配时返回可变重试状态机（热路径零堆分配）。
    #[inline]
    pub(crate) fn retry_mut_if_init(&mut self) -> Option<&mut RetryState> {
        self.cold.as_deref_mut().map(|c| &mut c.retry)
    }

    /// 写入当前请求的 W3C 分布式链路追踪上下文。
    #[inline]
    pub(crate) fn set_trace_ctx(&mut self, trace_ctx: TraceContext) {
        self.trace_ctx = Some(trace_ctx);
    }

    /// 读取当前请求的 W3C 分布式链路追踪上下文。
    #[inline]
    pub(crate) fn trace_ctx(&self) -> Option<&TraceContext> {
        self.trace_ctx.as_ref()
    }

    /// 按「路由级 > 服务级 > 默认兼容策略」解析当前请求的编译期重试策略（零分配）。
    #[inline]
    pub(crate) fn effective_retry_policy(&self) -> &CompiledRetryPolicy {
        static DEFAULT_POLICY: OnceLock<CompiledRetryPolicy> = OnceLock::new();
        if let Some(entry) = self.matched_entry.as_ref() {
            if let Some(ref policy) = entry.payload.retry_policy {
                return policy;
            }
            if let Some(policy) = self
                .matched_service_policy()
                .and_then(|svc| svc.retry_policy.as_ref())
            {
                return policy;
            }
        }
        DEFAULT_POLICY.get_or_init(CompiledRetryPolicy::default)
    }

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

    /// 绑定当前请求选中的负载均衡节点及在途连接追踪开关。
    ///
    /// # 设计原理（Why）
    /// 直接消费选点返回的 `Arc<LbNode>`：开启连接追踪时将该句柄移入在途守卫，
    /// 插件上下文只共享克隆一次 `Arc<ServiceInstance>`，避免旧的
    /// “守卫克隆节点 Arc + 绑定再次克隆实例 Arc”双份原子引用计数写。
    /// 若此前已绑定旧节点（例如重试切换节点），旧守卫会在替换瞬间自动析构并归还计数。
    pub fn bind_target_node(&mut self, node: Arc<LbNode>, track_conns: bool) {
        self.core.target_instance = Some(node.instance.clone());
        self.in_flight_guard = track_conns.then(|| LbNode::acquire_in_flight_owned(node));
    }

    /// 显式释放当前请求的在途连接守卫（幂等）。
    pub fn release_target_instance(&mut self) {
        self.in_flight_guard = None;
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

    /// 取出当前请求的 Tap 采集器（用于 `logging` 阶段零克隆构造 [`TapEvent`]）。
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

    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    ///
    /// 直接借用锚定 `matched_entry` 中的 `Arc<Route>`，避免每请求克隆 `Arc<str>`。
    #[inline]
    pub fn route_id(&self) -> &str {
        self.matched_entry
            .as_ref()
            .map_or("unmatched", |entry| entry.route.id.as_ref())
    }

    /// 提取当前请求的目标服务名（零分配借用），供错误响应、Span 与访问日志共享。
    #[inline]
    pub(crate) fn target_service(&self) -> &str {
        if let Some(state) = self.mcp_ctx() {
            return state.upstream_service.as_deref().unwrap_or("mcp");
        }
        if let Some(tc) = self.grpc_transcode() {
            return tc.matched.binding.service_id.as_str();
        }
        self.route()
            .map(|r| match &r.target {
                UpstreamTarget::LoadBalance { service_name, .. } => service_name.as_str(),
                UpstreamTarget::Direct { host, .. } => host.as_str(),
                UpstreamTarget::Mcp => "mcp",
                UpstreamTarget::Static { site_id } => site_id.as_str(),
            })
            .unwrap_or("未知服务")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_lb::LbNode;
    use galax_model::ServiceInstance;
    use std::collections::HashMap;

    fn test_node(id: &str) -> Arc<LbNode> {
        Arc::new(LbNode::new(Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        })))
    }

    #[test]
    fn bind_target_node_tracks_in_flight_only_when_enabled() {
        let tracked = test_node("tracked");
        let untracked = test_node("untracked");
        let mut ctx = ProxyCtx::default();
        ctx.bind_target_node(tracked.clone(), true);
        assert_eq!(tracked.active_conns(), 1);
        assert_eq!(
            ctx.target_instance().map(|i| i.instance_id.as_str()),
            Some("tracked")
        );

        ctx.bind_target_node(untracked.clone(), false);
        assert_eq!(
            tracked.active_conns(),
            0,
            "替换目标时必须归还旧节点连接计数"
        );
        assert_eq!(
            untracked.active_conns(),
            0,
            "未启用连接追踪的节点不计入在途数"
        );
        assert_eq!(
            ctx.target_instance().map(|i| i.instance_id.as_str()),
            Some("untracked")
        );
        ctx.release_target_instance();
        assert_eq!(untracked.active_conns(), 0);
    }

    #[test]
    fn route_id_derives_from_core_matched_entry() {
        let ctx = ProxyCtx::default();
        assert_eq!(ctx.route_id(), "unmatched");
        let view = ProxyCtx::build_view(&ctx.core, ctx.matched_entry.as_ref(), ctx.cold.as_deref());
        assert_eq!(view.route_id, "unmatched");
    }

    #[test]
    fn core_request_keeps_hot_path_compact_with_cold_strings() {
        assert!(
            std::mem::size_of::<CoreRequest>() <= 112,
            "CoreRequest 热路径结构体应保持紧凑，实际大小={}B",
            std::mem::size_of::<CoreRequest>()
        );
        // 同步守卫真正每请求创建的 ProxyCtx 顶层尺寸，防止后续改动静默膨胀热路径上下文。
        assert!(
            std::mem::size_of::<ProxyCtx>() <= 384,
            "ProxyCtx 热路径结构体应保持紧凑，实际大小={}B",
            std::mem::size_of::<ProxyCtx>()
        );
    }
}
