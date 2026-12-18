use std::sync::Arc;

use galax_lb::{InFlightGuard, LbNode, ServiceLoadBalancer};
use galax_mcp::{EndpointMatch, McpGatewaySnapshot};
use galax_plugin::{CompiledPluginPipeline, PluginCtx, RequestInfo};
use galax_router::{Route, RouteEntry};

use crate::engine::{CompiledRoute, GatewayGeneration, RouteExecutor};
use crate::mcp::McpCtx;
use crate::metrics::GatewayMetrics;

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
    /// 是否为长连接请求（如 MCP SSE），用于 logging 阶段跳过请求耗时直方图统计
    pub(crate) is_long_connection: bool,
    /// WebSocket 连接是否已计入活跃指标，避免重复递增与确保释放时精确扣减
    pub(crate) has_incremented_ws_active: bool,
    /// 本请求是否已由本地静态资源执行器写出响应头；流式写回中途失败时用于抑制二次错误响应
    pub(crate) local_response_written: bool,
    /// 本地静态响应头已写出后，响应体流式传输是否发生读文件截断或写回异常
    pub(crate) local_response_stream_failed: bool,
    /// 请求体插件链是否已在控制面预读阶段对客户端原始请求体执行过。
    /// 用于避免 MCP `tools/call` 进入转发阶段后对转换后的上游请求体重复执行。
    request_body_filters_applied: bool,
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
            is_long_connection: false,
            has_incremented_ws_active: false,
            local_response_written: false,
            local_response_stream_failed: false,
            request_body_filters_applied: false,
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
        self.request_body_filters_applied
    }

    /// 将请求体插件链标记为已执行，防止转发阶段重复运行。
    #[inline]
    pub(crate) fn mark_request_body_filters_applied(&mut self) {
        self.request_body_filters_applied = true;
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
