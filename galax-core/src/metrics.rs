//! 网关实例级 Prometheus 指标。
//!
//! 每个网关拥有独立 `Registry`，指标计数不再通过进程级静态单例跨实例共享。
//! `/metrics` 端点同时收集 Pingora 全局指标与本网关 registry，支持同进程多网关和
//! 并行测试互不串台。
//!
//! 标签基数原则：仅使用受控标签（route / method / status / error_type / plugin）；
//! 严禁使用 path / client_ip / request_id / upstream_instance_ip 等高基数维度。

use prometheus::{
    HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Registry,
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};

/// 单个网关实例的 Prometheus 指标集合。
pub(crate) struct GatewayMetrics {
    /// 本网关独立注册表，供管理端点完整 gather。
    pub(crate) registry: Registry,
    /// 请求总数（含短路与代理错误）。
    pub(crate) requests: IntCounterVec,
    /// 请求端到端耗时分布（秒）。
    pub(crate) request_duration: HistogramVec,
    /// 上游代理错误计数。
    pub(crate) upstream_errors: IntCounterVec,
    /// 路由未命中计数。
    pub(crate) route_match_failures: IntCounter,
    /// 插件短路计数。
    pub(crate) plugin_short_circuits: IntCounterVec,
    /// 当前并发请求数。
    pub(crate) active_requests: IntGauge,
    /// 配置重建失败累计次数。
    pub(crate) config_rebuild_failures: IntCounter,
    /// 当前生效路由数。
    pub(crate) routes_count: IntGauge,
    /// 当前已应用配置事件序号。
    pub(crate) applied_config_sequence: IntGauge,
    /// 当前 WebSocket 活跃连接数。
    pub(crate) ws_active_connections: IntGauge,
    /// 上游连接建立与复用计数。
    pub(crate) upstream_connections: IntCounterVec,
    /// MCP 请求总数。
    pub(crate) mcp_requests: IntCounterVec,
    /// MCP 工具调用计数。
    pub(crate) mcp_tool_calls: IntCounterVec,
    /// MCP 工具调用耗时。
    pub(crate) mcp_tool_call_duration: HistogramVec,
    /// 当前活跃 SSE 会话数。
    pub(crate) mcp_active_sessions: IntGaugeVec,
    /// SSE 事件丢弃累计数。
    pub(crate) mcp_sse_dropped: IntCounter,
}

impl Default for GatewayMetrics {
    fn default() -> Self {
        Self::new().unwrap_or_else(|error| panic!("内置 Prometheus 指标定义非法: {error}"))
    }
}

impl GatewayMetrics {
    /// 创建一组独立注册的网关指标。
    ///
    /// # Errors
    /// 指标名称、帮助文本或标签定义非法，或同一注册表内出现重名指标时返回错误。
    pub(crate) fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let requests = register_int_counter_vec_with_registry!(
            "galax_requests_total",
            "网关处理的请求总数(含短路与代理错误)",
            &["route", "method", "status"],
            &registry
        )?;
        let request_duration = register_histogram_vec_with_registry!(
            "galax_request_duration_seconds",
            "请求端到端耗时分布(秒)",
            &["route", "method"],
            vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0
            ],
            &registry
        )?;
        let upstream_errors = register_int_counter_vec_with_registry!(
            "galax_upstream_errors_total",
            "上游代理错误总数(连接失败/无实例/内部错误)",
            &["route", "error_type"],
            &registry
        )?;
        let route_match_failures = register_int_counter_with_registry!(
            "galax_route_match_failures_total",
            "路由匹配失败(404)总数",
            &registry
        )?;
        let plugin_short_circuits = register_int_counter_vec_with_registry!(
            "galax_plugin_short_circuits_total",
            "插件短路拦截请求数",
            &["route", "plugin", "status"],
            &registry
        )?;
        let active_requests = register_int_gauge_with_registry!(
            "galax_active_requests",
            "当前并发处理的请求数(in-flight)",
            &registry
        )?;
        let config_rebuild_failures = register_int_counter_with_registry!(
            "galax_config_rebuild_failures",
            "配置热更新重建失败累计次数",
            &registry
        )?;
        let routes_count =
            register_int_gauge_with_registry!("galax_routes_count", "当前生效路由总数", &registry)?;
        let applied_config_sequence = register_int_gauge_with_registry!(
            "galax_applied_config_sequence",
            "当前实例已应用的配置事件序号",
            &registry
        )?;
        let ws_active_connections = register_int_gauge_with_registry!(
            "galax_ws_active_connections",
            "当前 WebSocket 活跃连接数(已升级)",
            &registry
        )?;
        let upstream_connections = register_int_counter_vec_with_registry!(
            "galax_upstream_connections_total",
            "上游连接建立与连接池复用总数",
            &["reused"],
            &registry
        )?;
        let mcp_requests = register_int_counter_vec_with_registry!(
            "galax_mcp_requests_total",
            "MCP 请求总数(按 JSON-RPC 方法与传输协议)",
            &["service", "method", "transport"],
            &registry
        )?;
        let mcp_tool_calls = register_int_counter_vec_with_registry!(
            "galax_mcp_tool_calls_total",
            "MCP 工具调用次数(按工具名与成功/失败)",
            &["service", "tool", "status"],
            &registry
        )?;
        let mcp_tool_call_duration = register_histogram_vec_with_registry!(
            "galax_mcp_tool_call_duration_seconds",
            "MCP 工具调用耗时分布(秒)",
            &["service", "tool"],
            vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0
            ],
            &registry
        )?;
        let mcp_active_sessions = register_int_gauge_vec_with_registry!(
            "galax_mcp_active_sessions",
            "当前活跃 SSE 会话数",
            &["transport"],
            &registry
        )?;
        let mcp_sse_dropped = register_int_counter_with_registry!(
            "galax_mcp_sse_dropped_total",
            "SSE 通道积压/关闭导致被丢弃的事件累计数",
            &registry
        )?;

        Ok(Self {
            registry,
            requests,
            request_duration,
            upstream_errors,
            route_match_failures,
            plugin_short_circuits,
            active_requests,
            config_rebuild_failures,
            routes_count,
            applied_config_sequence,
            ws_active_connections,
            upstream_connections,
            mcp_requests,
            mcp_tool_calls,
            mcp_tool_call_duration,
            mcp_active_sessions,
            mcp_sse_dropped,
        })
    }

    /// 将无符号配置事件序号安全转换为 Prometheus 有符号 gauge。
    pub(crate) fn set_applied_config_sequence(&self, sequence: u64) {
        self.applied_config_sequence
            .set(i64::try_from(sequence).unwrap_or(i64::MAX));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_registries_are_instance_scoped() {
        let first = GatewayMetrics::new().expect("指标应创建成功");
        let second = GatewayMetrics::new().expect("指标应创建成功");
        first.requests.with_label_values(&["r", "GET", "200"]).inc();
        assert_eq!(
            first.requests.with_label_values(&["r", "GET", "200"]).get(),
            1
        );
        assert_eq!(
            second
                .requests
                .with_label_values(&["r", "GET", "200"])
                .get(),
            0
        );
    }
}
