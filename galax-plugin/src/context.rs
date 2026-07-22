use crate::traits::GatewayPlugin;
use galax_discovery::ServiceInstance;
use galax_router::Route;
use std::sync::Arc;

/// 请求处理上下文，用于在 Pingora 代理周期的不同阶段传递路由与负载均衡状态。
///
/// 本类型定义在 `galax-plugin` crate(而非 `galax-core`),使 [`GatewayPlugin`](crate::GatewayPlugin)
/// trait 的回调方法可直接以 `&mut GatewayCtx` 入参,在阶段间共享请求级状态(如请求起始时刻、
/// 上游响应码),无需借助请求头等带外通道传递。`galax-core` 通过 re-export 复用本类型
/// 作为其 `ProxyHttp::CTX`。
pub struct GatewayCtx {
    /// 匹配到的运行时路由定义。以 Arc 共享注册中心内的不可变 Route，避免每请求深拷贝。
    pub matched_route: Option<Arc<Route>>,
    /// 匹配过程中解析出的路径参数（例如路径中的通配符）
    pub path_params: Vec<(String, String)>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<Arc<ServiceInstance>>,
    /// 缓存的插件链，零堆分配传递
    pub plugins: Option<Arc<[Arc<dyn GatewayPlugin>]>>,
    /// 请求进入时间，在 `early_request_filter` 记录，`logging` 阶段计算端到端耗时。
    /// 插件(如熔断器)亦可直接读取本字段计算代理耗时,无需再用请求头传递起始时刻。
    pub request_start: Option<std::time::Instant>,
    /// 上游响应状态码，在 `response_filter` 捕获，供 `logging` 提交 `REQUESTS` 指标。
    pub upstream_status: Option<u16>,
    /// 是否已被插件短路。用于 `logging` 阶段去重:短路请求已在 `request_filter` 计过
    /// `REQUESTS`，不再重复计数。
    pub short_circuited: bool,
    /// 是否为 WebSocket 请求。WS 不记 `REQUEST_DURATION`(连接时长语义不符)，仅记 `REQUESTS`。
    pub is_websocket: bool,

    /// WS 连接是否已计入 `WS_ACTIVE_CONNECTIONS`。
    /// 在 `response_filter` 收到 `101` 后置 true,`logging` 阶段据此 dec,保证 inc/dec 精确配对。
    pub ws_active_counted: bool,

    /// MCP 请求上下文,仅在命中 MCP 路由(`UpstreamTarget::Mcp`)时填充。
    /// 承载会话状态与 tools/call 数据面转换结果,在转发链各切面间传递。详见设计文档 §6.4。
    pub mcp: Option<galax_mcp::McpCtx>,
    /// 已读取的下游请求体字节数(请求级),供 body 大小限制插件在
    /// [`request_body_filter`](crate::GatewayPlugin::request_body_filter) 流式累计。
    pub request_body_bytes: u64,
    /// 已读取的上游响应体字节数(请求级),供 body 大小限制插件在
    /// [`response_body_filter`](crate::GatewayPlugin::response_body_filter) 流式累计。
    pub response_body_bytes: u64,
}

impl GatewayCtx {
    /// 返回当前请求的路由 ID,未匹配路由时返回 `"unmatched"`。
    /// 供指标标签统一提取,避免多处重复 `matched_route.as_ref().map(...)` 样板。
    pub fn route_id(&self) -> &str {
        self.matched_route
            .as_ref()
            .map(|r| r.id.as_str())
            .unwrap_or("unmatched")
    }
}
