//! 代理请求指标记账辅助。

use crate::metrics::GatewayMetrics;

/// 通过代理上下文的预绑定路由指标槽位记录请求计数，避免 MCP 控制面热路径
/// 每请求执行 Prometheus 标签哈希查找与全局锁竞争。
pub(crate) fn record_request_for_ctx(
    metrics: &GatewayMetrics,
    ctx: &crate::proxy::RequestState,
    method: &str,
    status: u16,
) {
    let route = ctx.route_id();
    let metric_cache = ctx
        .matched_entry
        .as_ref()
        .map_or(&metrics.unmatched_metrics, |entry| &entry.payload.metrics);
    metric_cache.record_request(metrics, route, method, status);
}
