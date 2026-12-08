//! 网关运行时指标定义。
//!
//! 所有指标通过 `prometheus` crate 注册到**全局静态 registry**,与 Pingora 自身指标
//! 共用同一 registry,由管理端点的 `prometheus::gather()` 统一收集并经 `/metrics` 暴露。
//!
//! **版本约束**:此处依赖的 `prometheus` 版本必须与 `pingora-core` 对齐(当前 0.13.4),
//! 否则不同版本的全局 registry 相互隔离,自定义指标无法被 gather 收集。
//!
//! **标签基数原则**:仅使用受控标签(route / method / status / error_type / plugin);
//! 严禁使用 path / client_ip / request_id / upstream_instance_ip 等高基数维度。

use prometheus::{
    HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, register_histogram_vec,
    register_int_counter, register_int_counter_vec, register_int_gauge, register_int_gauge_vec,
};
use std::sync::LazyLock;

/// 请求总数(含短路与代理错误)。标签:路由 / 方法 / HTTP 状态码。
pub static REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_requests_total",
        "网关处理的请求总数(含短路与代理错误)",
        &["route", "method", "status"]
    )
    .expect("注册 galax_requests_total 指标失败")
});

/// 请求端到端耗时分布(秒)。标签:路由 / 方法。
/// WebSocket 请求**不记**此项:其 logging 阶段 elapsed 为连接时长,语义不符。
pub static REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "galax_request_duration_seconds",
        "请求端到端耗时分布(秒)",
        &["route", "method"],
        vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0
        ]
    )
    .expect("注册 galax_request_duration_seconds 指标失败")
});

/// 上游代理错误计数。标签:路由 / 错误类型。
/// error_type: `connect_upstream_failed`(502) / `no_available_instance`(503) /
/// `internal_error`(500),与 `fail_to_proxy` 的错误分类对齐。
pub static UPSTREAM_ERRORS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_upstream_errors_total",
        "上游代理错误总数(连接失败/无实例/内部错误)",
        &["route", "error_type"]
    )
    .expect("注册 galax_upstream_errors_total 指标失败")
});

/// 路由未命中(404)计数。无标签:404 不存在 route 维度。
pub static ROUTE_MATCH_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!("galax_route_match_failures_total", "路由匹配失败(404)总数")
        .expect("注册 galax_route_match_failures_total 指标失败")
});

/// 插件短路拦截计数。标签:路由 / 插件名 / 短路状态码。
pub static PLUGIN_SHORT_CIRCUITS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_plugin_short_circuits_total",
        "插件短路拦截请求数",
        &["route", "plugin", "status"]
    )
    .expect("注册 galax_plugin_short_circuits_total 指标失败")
});

/// 当前并发处理的请求数(Gauge,即 in-flight requests)。
/// `request_filter` 入口 +1,`logging` 出口 -1。
/// 注意:Pingora CTX 为请求级,此指标统计的是**并发请求数**而非 TCP 连接数
/// (一个 keep-alive 连接可处理多请求)。不暴露实例级连接数(动态,会高基数)。
pub static ACTIVE_REQUESTS: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("galax_active_requests", "当前并发处理的请求数(in-flight)")
        .expect("注册 galax_active_requests 指标失败")
});

/// 配置热更新重建失败累计次数(Counter,单调递增)。
/// 在 `apply_dynamic` / `replace_discovered_services` 重建失败时 `inc()`,
/// 与 `Gateway::rebuild_fail_count`(AtomicU64)各自原子递增,值保持一致。
/// 采用 Counter 而非 Gauge:累计失败次数语义单调递增,且 `inc()` 原子递增
/// 可避免 `set(prev+1)` 在并发失败下的回退(两个后台 Service 可能同时失败)。
pub static CONFIG_REBUILD_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_config_rebuild_failures",
        "配置热更新重建失败累计次数"
    )
    .expect("注册 galax_config_rebuild_failures 指标失败")
});

/// 当前生效路由总数(Gauge)。在配置热更新成功后同步。
pub static ROUTES_COUNT: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("galax_routes_count", "当前生效路由总数")
        .expect("注册 galax_routes_count 指标失败")
});

/// 当前 WebSocket 活跃连接数(Gauge)。
/// 仅在上游返回 `101 Switching Protocols`(升级成功)后 +1,`logging` 阶段 -1。
/// 与 [`ACTIVE_REQUESTS`] 正交:后者统计所有并发请求,前者仅统计已升级的 WS 长连接。
pub static WS_ACTIVE_CONNECTIONS: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "galax_ws_active_connections",
        "当前 WebSocket 活跃连接数(已升级)"
    )
    .expect("注册 galax_ws_active_connections 指标失败")
});

/// 上游连接建立与复用计数。标签: `reused`（`true` 表示复用连接池连接，`false` 表示新建连接）。
pub static UPSTREAM_CONNECTIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_upstream_connections_total",
        "上游连接建立与连接池复用总数",
        &["reused"]
    )
    .expect("注册 galax_upstream_connections_total 指标失败")
});

// ==================== MCP 指标(设计文档 §12.1)====================

/// MCP 请求总数。标签:服务 / JSON-RPC 方法 / 传输协议(streamable|sse)。
pub static MCP_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_mcp_requests_total",
        "MCP 请求总数(按 JSON-RPC 方法与传输协议)",
        &["service", "method", "transport"]
    )
    .expect("注册 galax_mcp_requests_total 指标失败")
});

/// MCP 工具调用次数。标签:服务 / 工具名 / 状态(success|failure)。
pub static MCP_TOOL_CALLS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "galax_mcp_tool_calls_total",
        "MCP 工具调用次数(按工具名与成功/失败)",
        &["service", "tool", "status"]
    )
    .expect("注册 galax_mcp_tool_calls_total 指标失败")
});

/// MCP 工具调用耗时分布(秒)。标签:服务 / 工具名。
pub static MCP_TOOL_CALL_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "galax_mcp_tool_call_duration_seconds",
        "MCP 工具调用耗时分布(秒)",
        &["service", "tool"],
        vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0
        ]
    )
    .expect("注册 galax_mcp_tool_call_duration_seconds 指标失败")
});

/// 当前活跃 SSE 会话数。标签:传输协议(固定 sse)。
pub static MCP_ACTIVE_SESSIONS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "galax_mcp_active_sessions",
        "当前活跃 SSE 会话数",
        &["transport"]
    )
    .expect("注册 galax_mcp_active_sessions 指标失败")
});

/// SSE 通道背压满/已关闭导致事件被丢弃的累计数。
/// tools/call 响应被丢弃 = 调用方客户端收到 202 后永久等不到结果,
/// 此指标用于告警"慢读客户端导致响应丢失"。
pub static MCP_SSE_DROPPED: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_mcp_sse_dropped_total",
        "SSE 通道积压/关闭导致被丢弃的事件累计数"
    )
    .expect("注册 galax_mcp_sse_dropped_total 指标失败")
});
