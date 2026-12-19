use std::borrow::Cow;
use std::sync::Arc;

use galax_lb::{InFlightGuard, LbNode, ServiceLoadBalancer};
use galax_mcp::{EndpointMatch, McpGatewaySnapshot};
use galax_plugin::{CompiledPluginPipeline, PluginCtx, RequestInfo, UpstreamInfo};
use galax_router::{Route, RouteEntry};

use crate::engine::{CompiledRoute, GatewayGeneration, RouteExecutor};
use crate::mcp::McpCtx;
use crate::metrics::GatewayMetrics;

/// 请求生命周期状态机：单源表达请求的终结方式与连接可复用性。
///
/// # 设计原理（Why）
/// Pingora 的回调是线性但分段的（`request_filter`、`request_body_filter`、`fail_to_proxy`、
/// `logging` 等），过去用多个互斥布尔位在回调之间“打暗号”，极易出现状态组合漂移。
/// 将“路由中 / 转发上游 / 本地静态 / MCP 控制面 / 已短路 / 流式中断”收敛为显式枚举后，
/// 错误响应抑制、连接复用判定、指标记账与访问日志分支全部由状态机单源推导，新增协议
/// 或短路路径只需迁移状态，不再维护跨回调布尔位的一致性。
#[derive(Debug)]
pub(crate) enum RequestLifecycle {
    /// 入口阶段：尚未完成路由匹配与协议分流
    Routing,
    /// 正在代理到上游（HTTP/WebSocket 或 MCP 数据面转发）
    Proxying {
        /// 是否已计入 WebSocket 活跃连接指标（101 升级后置位，确保精确扣减）
        ws_active_counted: bool,
    },
    /// 本地静态资源响应
    LocalStatic(LocalStaticPhase),
    /// MCP 控制面本地响应（含 SSE 长连接）
    McpControl {
        /// 本地控制面响应的 HTTP 状态码
        status: u16,
        /// 是否为 SSE 长连接（日志阶段跳过耗时直方图）
        long_connection: bool,
    },
    /// 已被网关或前置/响应体插件短路拦截
    ShortCircuited(ShortCircuitPhase),
    /// 本地响应头已写出后，响应体流式传输失败（读文件截断或写回异常）
    StreamAborted,
}

/// 本地静态资源响应的写出阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalStaticPhase {
    /// 正在解析与打开文件，尚未写出响应头
    Resolving,
    /// 响应头已写出（响应体可能仍在流式传输）
    Committed,
}

/// 短路拦截的终态细节。
#[derive(Debug, Clone)]
pub(crate) struct ShortCircuitPhase {
    /// 短路响应状态码
    pub status: u16,
    /// 短路来源（网关子模块名或插件静态名称）
    pub source: &'static str,
    /// 短路原因（可选）
    pub reason: Option<Cow<'static, str>>,
    /// 是否在响应体阶段被截断（下游已收到部分流，连接不可复用）
    pub truncated: bool,
}

/// 请求体插件链执行进度，防止 MCP 控制面预读与转发阶段重复执行同一链路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RequestBodyStage {
    /// 尚未执行
    #[default]
    Pending,
    /// 已执行（成功、短路或 Fail-Closed 失败均视为已完成）
    Applied,
}

/// 网关代理冷路径扩展状态（仅在连接重试或 MCP 协议请求时按需堆分配，减小热路径 `ProxyCtx` 体积）。
#[derive(Default)]
pub struct ColdCtx {
    /// 本请求内连接失败并已记录避让的实例 ID 列表
    pub failed_instances: Vec<String>,
    /// MCP 控制面/数据面请求状态
    pub mcp_ctx: Option<McpCtx>,
    /// 路由阶段同代际快照预匹配的 MCP 端点与快照句柄，避免进入控制面后二次加载/重匹配。
    pub mcp_dispatch: Option<(Arc<McpGatewaySnapshot>, EndpointMatch)>,
}

/// 网关核心数据面代理上下文（实现 Pingora `ProxyHttp::CTX`）。
///
/// 通过单字段 `matched_entry: Option<Arc<RouteEntry<CompiledRoute>>>` 统一持有路由定义、
/// 编译期插件流水线、Peer 策略与 LB 句柄，将每次请求的 5 次 `Arc::clone` 合并为 1 次，
/// 并支持通过字段拆分借用彻底消除各生命周期阶段的 `plugins.clone()`。
pub struct ProxyCtx {
    /// 当前网关实例的指标集合；由 `ProxyEngine::new_ctx` 注入。
    pub(crate) metrics: Arc<GatewayMetrics>,
    /// 透传给插件流水线的精简请求上下文
    pub plugin: PluginCtx,
    /// 匹配到的编译期路由节点（单次 Arc 持有 Route + Plugins + DirectTarget + 槽位索引）
    pub matched_entry: Option<Arc<RouteEntry<CompiledRoute>>>,
    /// 请求入口阶段捕获的权威运行代际快照，供后续 `upstream_peer` 与超时期全程免重加载复用
    pub(crate) generation: Option<Arc<GatewayGeneration>>,
    /// 强类型在途连接数 RAII 守卫：随重试替换或上下文析构自动归还 `active_conns`
    in_flight_guard: Option<InFlightGuard>,
    /// 上游建连阶段自动重试次数
    pub upstream_retry_count: u8,
    /// 上游连接是否来自连接池复用
    pub upstream_reused: Option<bool>,
    /// 请求生命周期显式状态机
    lifecycle: RequestLifecycle,
    /// 请求体插件链执行进度（MCP 转发防重入）
    request_body_stage: RequestBodyStage,
    /// 本请求已解析的负载均衡器句柄（供重试、被动健康检查与日志阶段复用）
    resolved_lb: Option<Arc<ServiceLoadBalancer>>,
    /// 冷路径/MCP 按需扩展上下文
    cold: Option<Box<ColdCtx>>,
}

impl ProxyCtx {
    /// 使用所属网关实例的指标集合创建请求上下文。
    ///
    /// # 设计原理（Why）
    /// Prometheus 指标集合必须在网关实例初始化时一次性构造并长期复用。请求级只克隆
    /// `Arc` 句柄，既不重复注册指标，也不在热路径产生 Registry 与标签对象分配。
    pub(crate) fn new(metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            metrics,
            plugin: PluginCtx::default(),
            matched_entry: None,
            generation: None,
            in_flight_guard: None,
            upstream_retry_count: 0,
            upstream_reused: None,
            lifecycle: RequestLifecycle::Routing,
            request_body_stage: RequestBodyStage::Pending,
            resolved_lb: None,
            cold: None,
        }
    }
}

#[cfg(test)]
impl Default for ProxyCtx {
    fn default() -> Self {
        Self::new(Arc::new(
            GatewayMetrics::new().expect("测试用 Prometheus 指标定义必须合法"),
        ))
    }
}

impl ProxyCtx {
    #[inline]
    pub fn route(&self) -> Option<&Arc<Route>> {
        self.matched_entry.as_ref().map(|e| &e.route)
    }

    /// 返回请求体插件链是否已执行。
    #[inline]
    pub(crate) fn request_body_filters_applied(&self) -> bool {
        matches!(self.request_body_stage, RequestBodyStage::Applied)
    }

    /// 将请求体插件链标记为已执行，防止转发阶段重复运行。
    #[inline]
    pub(crate) fn mark_request_body_filters_applied(&mut self) {
        self.request_body_stage = RequestBodyStage::Applied;
    }

    /// 返回当前请求生命周期状态的只读引用。
    #[inline]
    pub(crate) fn lifecycle(&self) -> &RequestLifecycle {
        &self.lifecycle
    }

    /// 路由命中后按协议执行器进入初始生命周期状态。
    #[inline]
    pub(crate) fn begin_executor(&mut self, executor: RouteExecutor) {
        self.lifecycle = match executor {
            RouteExecutor::Static => RequestLifecycle::LocalStatic(LocalStaticPhase::Resolving),
            RouteExecutor::Http | RouteExecutor::Mcp => RequestLifecycle::Proxying {
                ws_active_counted: false,
            },
        };
    }

    /// 标记网关或插件已写出短路响应（连接默认可复用）。
    pub(crate) fn mark_short_circuit(
        &mut self,
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
    ) {
        self.lifecycle = RequestLifecycle::ShortCircuited(ShortCircuitPhase {
            status,
            source,
            reason,
            truncated: false,
        });
    }

    /// 标记响应体阶段截断（下游已收到部分响应体，连接不可复用）。
    pub(crate) fn mark_response_body_truncated(
        &mut self,
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
    ) {
        self.lifecycle = RequestLifecycle::ShortCircuited(ShortCircuitPhase {
            status,
            source,
            reason,
            truncated: true,
        });
    }

    /// 标记进入 MCP 控制面本地响应（含 SSE 长连接）。
    #[inline]
    pub(crate) fn mark_mcp_control(&mut self, status: u16, long_connection: bool) {
        self.lifecycle = RequestLifecycle::McpControl {
            status,
            long_connection,
        };
    }

    /// 请求是否被网关/插件短路拦截。
    #[inline]
    pub(crate) fn is_short_circuited(&self) -> bool {
        matches!(self.lifecycle, RequestLifecycle::ShortCircuited(_))
    }

    /// 是否为网关自管的本地响应（短路或 MCP 控制面），此类路径自行记录请求指标。
    #[inline]
    pub(crate) fn is_gateway_local_response(&self) -> bool {
        self.is_short_circuited() || matches!(self.lifecycle, RequestLifecycle::McpControl { .. })
    }

    /// 返回短路/MCP 控制面响应的状态码。
    #[inline]
    pub(crate) fn short_circuit_status(&self) -> Option<u16> {
        match &self.lifecycle {
            RequestLifecycle::ShortCircuited(phase) => Some(phase.status),
            RequestLifecycle::McpControl { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// 返回短路来源（MCP 控制面统一视为 `"MCP"`）。
    #[inline]
    pub(crate) fn short_circuit_plugin(&self) -> Option<&'static str> {
        match &self.lifecycle {
            RequestLifecycle::ShortCircuited(phase) => Some(phase.source),
            RequestLifecycle::McpControl { .. } => Some("MCP"),
            _ => None,
        }
    }

    /// 返回短路原因。
    #[inline]
    pub(crate) fn short_circuit_reason(&self) -> Option<&str> {
        match &self.lifecycle {
            RequestLifecycle::ShortCircuited(phase) => phase.reason.as_deref(),
            _ => None,
        }
    }

    /// 返回最终响应状态码：短路/MCP 控制面读取状态机，其余回退上游状态码。
    #[inline]
    pub(crate) fn final_status(&self) -> u16 {
        self.short_circuit_status()
            .unwrap_or_else(|| self.plugin.upstream_status().unwrap_or(502))
    }

    /// 标记本地静态响应头已成功写出。
    #[inline]
    pub(crate) fn mark_local_static_committed(&mut self) {
        if matches!(
            self.lifecycle,
            RequestLifecycle::LocalStatic(LocalStaticPhase::Resolving)
        ) {
            self.lifecycle = RequestLifecycle::LocalStatic(LocalStaticPhase::Committed);
        }
    }

    /// 标记本地响应流式传输失败（读文件截断或写回异常）。
    #[inline]
    pub(crate) fn mark_local_response_stream_failed(&mut self) {
        self.lifecycle = RequestLifecycle::StreamAborted;
    }

    /// 本地静态响应头是否已写出。
    #[inline]
    pub(crate) fn is_local_response_committed(&self) -> bool {
        matches!(
            self.lifecycle,
            RequestLifecycle::LocalStatic(LocalStaticPhase::Committed)
        )
    }

    /// 本地响应流式传输是否已异常中断。
    #[inline]
    pub(crate) fn is_stream_aborted(&self) -> bool {
        matches!(self.lifecycle, RequestLifecycle::StreamAborted)
    }

    /// 是否已计入 WebSocket 活跃连接指标。
    #[inline]
    pub(crate) fn ws_active_counted(&self) -> bool {
        matches!(
            self.lifecycle,
            RequestLifecycle::Proxying {
                ws_active_counted: true
            }
        )
    }

    /// 标记当前请求已计入 WebSocket 活跃连接指标。
    #[inline]
    pub(crate) fn mark_ws_active_counted(&mut self) {
        if let RequestLifecycle::Proxying { ws_active_counted } = &mut self.lifecycle {
            *ws_active_counted = true;
        }
    }

    /// 是否为长连接请求（如 MCP SSE），日志阶段据此跳过耗时直方图。
    #[inline]
    pub(crate) fn is_long_connection(&self) -> bool {
        matches!(
            self.lifecycle,
            RequestLifecycle::McpControl {
                long_connection: true,
                ..
            }
        )
    }

    /// 本地响应已写出/流式中断或已短路时，抑制 Pingora 伪错误日志。
    #[inline]
    pub(crate) fn suppress_proxy_error_log(&self) -> bool {
        self.is_gateway_local_response()
            || self.is_local_response_committed()
            || self.is_stream_aborted()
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

    /// 获取当前请求生效的负载均衡器只读引用。
    ///
    /// # 设计原理（Why）
    /// 常规热路径下，请求已在路由阶段锚定 `generation` 与 `matched_entry.payload.service_slot`，
    /// 直接通过槽位索引借用 `&ServiceLoadBalancer` 可彻底消除每请求 `Arc::clone/drop`
    /// 引发的多核原子引用计数缓存行乒乓；仅在懒加载回退、watch 已关闭或无槽位（如 MCP）
    /// 时才回落读取 `resolved_lb`。
    #[inline]
    pub fn active_lb(&self) -> Option<&ServiceLoadBalancer> {
        if let Some(lb) = self.resolved_lb.as_deref() {
            return Some(lb);
        }
        let slot = self.matched_entry.as_ref()?.payload.service_slot?;
        self.generation
            .as_deref()?
            .service_policy_by_slot(slot)?
            .lb
            .lb
            .as_deref()
    }

    #[inline]
    pub fn failed_instances(&self) -> &[String] {
        self.cold
            .as_deref()
            .map(|c| c.failed_instances.as_slice())
            .unwrap_or(&[])
    }

    pub fn push_failed_instance(&mut self, id: String) {
        self.cold
            .get_or_insert_with(Default::default)
            .failed_instances
            .push(id);
    }

    #[inline]
    pub fn mcp_ctx(&self) -> Option<&McpCtx> {
        self.cold.as_deref().and_then(|c| c.mcp_ctx.as_ref())
    }

    #[inline]
    pub fn mcp_ctx_mut(&mut self) -> Option<&mut McpCtx> {
        self.cold.as_deref_mut().and_then(|c| c.mcp_ctx.as_mut())
    }

    pub fn set_mcp_ctx(&mut self, state: McpCtx) {
        self.cold.get_or_insert_with(Default::default).mcp_ctx = Some(state);
    }

    pub fn set_mcp_dispatch(&mut self, snapshot: Arc<McpGatewaySnapshot>, endpoint: EndpointMatch) {
        self.cold.get_or_insert_with(Default::default).mcp_dispatch = Some((snapshot, endpoint));
    }

    pub fn take_mcp_dispatch(&mut self) -> Option<(Arc<McpGatewaySnapshot>, EndpointMatch)> {
        self.cold.as_deref_mut().and_then(|c| c.mcp_dispatch.take())
    }

    /// 绑定当前请求选中的负载均衡节点及在途连接追踪开关。
    ///
    /// # 设计原理（Why）
    /// 直接消费选点返回的 `Arc<LbNode>`：开启连接追踪时将该句柄移入在途守卫，
    /// 插件上下文只共享克隆一次 `Arc<ServiceInstance>`，避免旧的
    /// “守卫克隆节点 Arc + 绑定再次克隆实例 Arc”双份原子引用计数写。
    /// 若此前已绑定旧节点（例如重试切换节点），旧守卫会在替换瞬间自动析构并归还计数。
    pub fn bind_target_node(&mut self, node: Arc<LbNode>, track_conns: bool) {
        self.plugin.set_target_instance(node.instance.clone());
        self.in_flight_guard = track_conns.then(|| LbNode::acquire_in_flight_owned(node));
    }

    /// 显式释放当前请求的在途连接守卫（幂等）。
    pub fn release_target_instance(&mut self) {
        self.in_flight_guard = None;
    }

    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    ///
    /// 路由 ID 唯一归属 [`PluginCtx`] 请求元数据（路由匹配后由核心一次性写入），
    /// 此处委托读取，消除 `ProxyCtx` 与 `PluginCtx` 双份字段在无插件路由上的语义漂移。
    #[inline]
    pub fn route_id(&self) -> &str {
        self.plugin.route_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_lb::LbNode;
    use galax_model::ServiceInstance;
    use galax_plugin::UpstreamInfo;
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
            ctx.plugin.target_instance().map(|i| i.instance_id.as_str()),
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
            ctx.plugin.target_instance().map(|i| i.instance_id.as_str()),
            Some("untracked")
        );
        ctx.release_target_instance();
        assert_eq!(untracked.active_conns(), 0);
    }

    #[test]
    fn route_id_delegates_to_plugin_ctx_single_source() {
        let mut ctx = ProxyCtx::default();
        assert_eq!(ctx.route_id(), "unmatched");
        ctx.plugin.set_route_id(Arc::from("route-a"));
        assert_eq!(
            ctx.route_id(),
            "route-a",
            "ProxyCtx 路由 ID 必须读取 PluginCtx 单一数据源"
        );
    }
}
