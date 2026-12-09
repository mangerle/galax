use std::sync::Arc;

use galax_common::ServiceInstance;
use galax_lb::{InFlightGuard, ServiceLoadBalancer};
use galax_plugin::{CompiledPluginPipeline, PluginCtx};
use galax_router::Route;

use crate::mcp::McpCtx;
use crate::proxy::timeout::PrecomputedPeerPolicy;

/// 网关核心数据面代理上下文（实现 Pingora `ProxyHttp::CTX`）。
///
/// 将引擎私有的路由对象、强类型 LB 连接守卫、重试避让列表、MCP 控制面上下文
/// 与透传给插件流水线的轻量 [`PluginCtx`] 彻底分离，消除跨层耦合。
#[derive(Default)]
pub struct ProxyCtx {
    /// 透传给插件流水线的精简请求上下文
    pub plugin: PluginCtx,
    /// 匹配到的运行时路由定义
    pub matched_route: Option<Arc<Route>>,
    /// 预编译的按阶段分桶插件流水线
    pub plugins: Option<Arc<CompiledPluginPipeline>>,
    /// 编译期预计算的 Peer 策略（ALPN + 四级超时 + TCP Keepalive）
    pub peer_policy: Option<PrecomputedPeerPolicy>,
    /// 编译期预绑定的负载均衡器句柄（热路径零注册表查表）
    pub compiled_lb: Option<Arc<ServiceLoadBalancer>>,
    /// 强类型在途连接数 RAII 守卫：随重试替换或上下文析构自动归还 `active_conns`
    in_flight_guard: Option<InFlightGuard>,
    /// 本请求内连接失败并已记录避让的实例 ID 列表
    pub failed_instances: Vec<String>,
    /// 上游建连阶段自动重试次数
    pub upstream_retry_count: u8,
    /// 上游连接是否来自连接池复用
    pub upstream_reused: Option<bool>,
    /// MCP 控制面/数据面请求状态
    pub mcp_ctx: Option<McpCtx>,
}

impl ProxyCtx {
    /// 绑定当前请求选中的目标物理实例与可选在途连接守卫。
    ///
    /// 若此前已绑定旧实例（例如重试切换节点），旧守卫会在替换瞬间自动析构并归还计数。
    pub fn bind_target_instance(
        &mut self,
        instance: Arc<ServiceInstance>,
        guard: Option<InFlightGuard>,
    ) {
        self.in_flight_guard = guard;
        self.plugin.target_instance = Some(instance);
    }

    /// 显式释放当前请求的在途连接守卫（幂等）。
    pub fn release_target_instance(&mut self) {
        self.in_flight_guard = None;
    }

    /// 返回当前请求的路由 ID，未匹配路由时返回 `"unmatched"`。
    #[inline]
    pub fn route_id(&self) -> &str {
        self.matched_route
            .as_ref()
            .map(|r| r.id.as_str())
            .unwrap_or("unmatched")
    }
}
