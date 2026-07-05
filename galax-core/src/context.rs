use galax_discovery::ServiceInstance;
use galax_plugin::GatewayPlugin;
use galax_router::Route;
use std::collections::HashMap;
use std::sync::Arc;

/// 请求处理上下文，用于在 Pingora 代理周期的不同阶段传递路由与负载均衡状态。
pub struct GatewayCtx {
    /// 匹配到的运行时路由定义
    pub matched_route: Option<Route>,
    /// 匹配过程中解析出的路径参数（例如路径中的通配符）
    pub path_params: HashMap<String, String>,
    /// 最终挑选出的物理服务后端实例
    pub target_instance: Option<ServiceInstance>,
    /// 当前请求命中的所有插件链（全局 + 局部）的堆指针拷贝，后续阶段直接读取以消除 Map 查询
    pub plugins: Option<Vec<Arc<dyn GatewayPlugin>>>,
    // ── 可观测性埋点字段 ──
    /// 请求进入时间，在 `early_request_filter` 记录，`logging` 阶段计算端到端耗时。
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
