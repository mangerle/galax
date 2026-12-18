//! 网关实例级 Prometheus 指标。
//!
//! 每个网关拥有独立 `Registry`，指标计数不再通过进程级静态单例跨实例共享。
//! `/metrics` 端点同时收集 Pingora 全局指标与本网关 registry，支持同进程多网关和
//! 并行测试互不串台。
//!
//! 标签基数原则：仅使用受控标签（route / method / status / error_type / plugin）；
//! 严禁使用 path / client_ip / request_id / upstream_instance_ip 等高基数维度。

use std::sync::{Arc, OnceLock};

use prometheus::{
    HistogramVec, IntCounter, IntCounterVec, IntGauge, Registry,
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};

use crate::proxy::metrics_labels::{metric_method_label, metric_status_label};
use crate::sharded_metrics::{
    ShardedBoolCounterVec, ShardedCounter, ShardedHistogram, ShardedIntCounter, ShardedIntGauge,
    ShardedLabeledCounterVec, ShardedLabeledHistogramVec,
};

/// 单个网关实例的 Prometheus 指标集合。
pub(crate) struct GatewayMetrics {
    /// 本网关独立注册表，供管理端点完整 gather。
    pub(crate) registry: Registry,
    /// 请求总数（含短路与代理错误）：按标签组合分片计数，抓取期聚合。
    pub(crate) requests: ShardedLabeledCounterVec,
    /// 请求端到端耗时分布（秒）：按标签组合分片直方图，抓取期聚合。
    pub(crate) request_duration: ShardedLabeledHistogramVec,
    /// 上游代理错误计数。
    pub(crate) upstream_errors: IntCounterVec,
    /// 路由未命中计数（分片无锁计数器）。
    pub(crate) route_match_failures: ShardedCounter,
    /// 插件短路计数。
    pub(crate) plugin_short_circuits: IntCounterVec,
    /// 当前并发请求数（128B 缓存行对齐分片 Gauge，消除多核热路径伪共享）。
    pub(crate) active_requests: ShardedIntGauge,
    /// 配置重建失败累计次数。
    pub(crate) config_rebuild_failures: IntCounter,
    /// 当前生效路由数。
    pub(crate) routes_count: IntGauge,
    /// 当前已应用实例内本地修订号。
    pub(crate) applied_local_revision: IntGauge,
    /// 当前 WebSocket 活跃连接数。
    pub(crate) ws_active_connections: IntGauge,
    /// 上游连接建立与连接池复用总数（分片二元计数器，消除多核热路径缓存行争用）。
    pub(crate) upstream_connections: ShardedBoolCounterVec,
    /// MCP 协议路由未命中/转发前降级使用的 `unmatched` 固定指标槽位缓存。
    pub(crate) unmatched_metrics: RouteMetricCache,
    /// MCP 请求总数。
    pub(crate) mcp_requests: IntCounterVec,
    /// MCP 工具调用计数。
    pub(crate) mcp_tool_calls: IntCounterVec,
    /// MCP 工具调用耗时。
    pub(crate) mcp_tool_call_duration: HistogramVec,
    /// 预绑定 `transport="sse"` 标签的活跃 SSE 会话 Gauge，避免建连/断连路径重复查标签表。
    pub(crate) mcp_active_sessions_sse: IntGauge,
    /// SSE 事件丢弃累计数。
    pub(crate) mcp_sse_dropped: IntCounter,
}

impl GatewayMetrics {
    /// 创建一组独立注册的网关指标。
    ///
    /// # Errors
    /// 指标名称、帮助文本或标签定义非法，或同一注册表内出现重名指标时返回错误。
    pub(crate) fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let requests = ShardedLabeledCounterVec::new(
            "galax_requests_total",
            "网关处理的请求总数(含短路与代理错误)",
            &["route", "method", "status"],
        )?;
        registry.register(Box::new(requests.clone()))?;
        let request_duration = ShardedLabeledHistogramVec::new(
            "galax_request_duration_seconds",
            "请求端到端耗时分布(秒)",
            &["route", "method"],
        )?;
        registry.register(Box::new(request_duration.clone()))?;
        let upstream_errors = register_int_counter_vec_with_registry!(
            "galax_upstream_errors_total",
            "上游代理错误总数(连接失败/无实例/内部错误)",
            &["route", "error_type"],
            &registry
        )?;
        let route_match_failures =
            ShardedCounter::new("galax_route_match_failures_total", "路由匹配失败(404)总数")?;
        registry.register(Box::new(route_match_failures.clone()))?;
        let plugin_short_circuits = register_int_counter_vec_with_registry!(
            "galax_plugin_short_circuits_total",
            "插件短路拦截请求数",
            &["route", "plugin", "status"],
            &registry
        )?;
        let active_requests =
            ShardedIntGauge::new("galax_active_requests", "当前并发处理的请求数(in-flight)")?;
        registry.register(Box::new(active_requests.clone()))?;
        let config_rebuild_failures = register_int_counter_with_registry!(
            "galax_config_rebuild_failures",
            "配置热更新重建失败累计次数",
            &registry
        )?;
        let routes_count =
            register_int_gauge_with_registry!("galax_routes_count", "当前生效路由总数", &registry)?;
        let applied_local_revision = register_int_gauge_with_registry!(
            "galax_applied_local_revision",
            "当前实例已应用的实例内本地修订号",
            &registry
        )?;
        let ws_active_connections = register_int_gauge_with_registry!(
            "galax_ws_active_connections",
            "当前 WebSocket 活跃连接数(已升级)",
            &registry
        )?;
        let upstream_connections = ShardedBoolCounterVec::new(
            "galax_upstream_connections_total",
            "上游连接建立与连接池复用总数",
            "reused",
        )?;
        registry.register(Box::new(upstream_connections.clone()))?;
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
        let mcp_active_sessions_vec = register_int_gauge_vec_with_registry!(
            "galax_mcp_active_sessions",
            "当前活跃 SSE 会话数",
            &["transport"],
            &registry
        )?;
        let mcp_active_sessions_sse = mcp_active_sessions_vec.with_label_values(&["sse"]);
        drop(mcp_active_sessions_vec);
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
            applied_local_revision,
            ws_active_connections,
            upstream_connections,
            unmatched_metrics: RouteMetricCache::default(),
            mcp_requests,
            mcp_tool_calls,
            mcp_tool_call_duration,
            mcp_active_sessions_sse,
            mcp_sse_dropped,
        })
    }

    /// 将无符号实例内本地修订号安全转换为 Prometheus 有符号 gauge。
    pub(crate) fn set_applied_local_revision(&self, local_revision: u64) {
        self.applied_local_revision
            .set(i64::try_from(local_revision).unwrap_or(i64::MAX));
    }

    /// 获取指定 request 标签组合的分片请求计数器句柄（缓存于路由指标槽位）。
    #[inline]
    pub(crate) fn request_counter(
        &self,
        route: &str,
        method_label: &str,
        status_label: &str,
    ) -> Arc<ShardedIntCounter> {
        self.requests
            .counter_for(&[route, method_label, status_label])
    }

    /// 获取指定 request_duration 标签组合的分片直方图句柄（缓存于路由指标槽位）。
    #[inline]
    pub(crate) fn request_histogram(
        &self,
        route: &str,
        method_label: &str,
    ) -> Arc<ShardedHistogram> {
        self.request_duration.histogram_for(&[route, method_label])
    }

    /// 获取预绑定的上游连接复用/新建分片计数器，热路径零锁、零哈希、零伪共享。
    #[inline]
    pub(crate) fn upstream_connections_counter(&self, reused: bool) -> &ShardedIntCounter {
        self.upstream_connections.counter(reused)
    }
}

/// 路由级高频状态码静态槽位数量（覆盖常见重定向/Range/校验类状态码）。
const COMMON_STATUS_COUNT: usize = 25;
/// 路由级 HTTP 方法静态槽位数量（9 个标准方法 + 1 个 `other` 兜底）。
const METHOD_SLOT_COUNT: usize = 10;
/// 上游错误类型静态槽位数量。
const UPSTREAM_ERROR_SLOT_COUNT: usize = 4;
/// 高频短路（来源, 状态码）静态槽位数量。
const SHORT_CIRCUIT_SLOT_COUNT: usize = 23;

/// 将 HTTP 方法映射为静态槽位索引与降基数标签名。
#[inline]
fn method_slot_index(method: &str) -> (usize, &'static str) {
    match method {
        "GET" => (0, "GET"),
        "POST" => (1, "POST"),
        "PUT" => (2, "PUT"),
        "DELETE" => (3, "DELETE"),
        "PATCH" => (4, "PATCH"),
        "HEAD" => (5, "HEAD"),
        "OPTIONS" => (6, "OPTIONS"),
        "TRACE" => (7, "TRACE"),
        "CONNECT" => (8, "CONNECT"),
        _ => (9, "other"),
    }
}

/// 将高频 HTTP 状态码映射为静态槽位索引与静态标签名。
#[inline]
fn common_status_slot(status: u16) -> Option<(usize, &'static str)> {
    match status {
        200 => Some((0, "200")),
        201 => Some((1, "201")),
        202 => Some((2, "202")),
        204 => Some((3, "204")),
        206 => Some((4, "206")),
        301 => Some((5, "301")),
        302 => Some((6, "302")),
        304 => Some((7, "304")),
        307 => Some((8, "307")),
        308 => Some((9, "308")),
        400 => Some((10, "400")),
        401 => Some((11, "401")),
        403 => Some((12, "403")),
        404 => Some((13, "404")),
        405 => Some((14, "405")),
        409 => Some((15, "409")),
        410 => Some((16, "410")),
        415 => Some((17, "415")),
        422 => Some((18, "422")),
        429 => Some((19, "429")),
        499 => Some((20, "499")),
        500 => Some((21, "500")),
        502 => Some((22, "502")),
        503 => Some((23, "503")),
        504 => Some((24, "504")),
        _ => None,
    }
}

/// 将上游代理错误类型映射为固定槽位索引与静态标签名。
#[inline]
fn upstream_error_slot(error_type: &str) -> Option<(usize, &'static str)> {
    match error_type {
        "connect_upstream_failed" => Some((0, "connect_upstream_failed")),
        "no_available_instance" => Some((1, "no_available_instance")),
        "upstream_timeout" => Some((2, "upstream_timeout")),
        "internal_error" => Some((3, "internal_error")),
        _ => None,
    }
}

/// 将高频（短路来源, 状态码）映射为固定槽位索引，消除 404/限流/鉴权风暴下的指标 `RwLock` 争用。
#[inline]
fn short_circuit_slot(source: &str, status: u16) -> Option<(usize, &'static str, &'static str)> {
    match (source, status) {
        ("Router", 404) => Some((0, "Router", "404")),
        ("Router", 400) => Some((1, "Router", "400")),
        ("ControlPlane", 503) => Some((2, "ControlPlane", "503")),
        ("RateLimit", 429) => Some((3, "RateLimit", "429")),
        ("ConcurrencyLimit", 429) => Some((4, "ConcurrencyLimit", "429")),
        ("ConcurrencyLimit", 503) => Some((5, "ConcurrencyLimit", "503")),
        ("AdaptiveConcurrency", 429) => Some((6, "AdaptiveConcurrency", "429")),
        ("AdaptiveConcurrency", 503) => Some((7, "AdaptiveConcurrency", "503")),
        ("CircuitBreaker", 503) => Some((8, "CircuitBreaker", "503")),
        ("IPRestriction", 403) => Some((9, "IPRestriction", "403")),
        ("TimeBasedAccess", 403) => Some((10, "TimeBasedAccess", "403")),
        ("BasicAuth", 401) => Some((11, "BasicAuth", "401")),
        ("Jwt", 401) => Some((12, "Jwt", "401")),
        ("ApiKey", 401) => Some((13, "ApiKey", "401")),
        ("ApiSignature", 401) => Some((14, "ApiSignature", "401")),
        ("WafLite", 403) => Some((15, "WafLite", "403")),
        ("BodySizeLimit", 413) => Some((16, "BodySizeLimit", "413")),
        ("RequestValidator", 400) => Some((17, "RequestValidator", "400")),
        ("RequestDecompression", 400) => Some((18, "RequestDecompression", "400")),
        ("RequestDecompression", 413) => Some((19, "RequestDecompression", "413")),
        ("Cors", 204) => Some((20, "Cors", "204")),
        ("ResponseCache", 200) => Some((21, "ResponseCache", "200")),
        ("Mock", 200) => Some((22, "Mock", "200")),
        _ => None,
    }
}

/// 单个 HTTP 方法下的预绑定指标槽位（仅方法实际命中时按需分配）。
struct MethodMetricSlot {
    duration: OnceLock<Arc<ShardedHistogram>>,
    statuses: [OnceLock<Arc<ShardedIntCounter>>; COMMON_STATUS_COUNT],
}

impl Default for MethodMetricSlot {
    fn default() -> Self {
        Self {
            duration: OnceLock::new(),
            statuses: std::array::from_fn(|_| OnceLock::new()),
        }
    }
}

/// 单条路由惰性指标槽位表：方法与错误/短路表均按首次实际命中分层分配。
///
/// # 设计原理（Why）
/// 原实现首次命中任意指标即分配包含全部 10 个方法 × 13 状态码及 27 个错误/短路槽位的
/// 大结构（约 3 KiB/活跃路由），十万级活跃路由会带来数百 MB 常驻开销。改为分层
/// `OnceLock<Box<_>>` 后，常见 GET 200 路由仅分配根槽位 + 单个方法槽位，错误与短路
/// 槽位只在真实发生时才分配，热路径仍保持无锁原子读取。
struct RouteMetricSlots {
    methods: [OnceLock<Box<MethodMetricSlot>>; METHOD_SLOT_COUNT],
    upstream_errors: OnceLock<Box<[OnceLock<IntCounter>; UPSTREAM_ERROR_SLOT_COUNT]>>,
    short_circuits: OnceLock<Box<[OnceLock<IntCounter>; SHORT_CIRCUIT_SLOT_COUNT]>>,
}

impl Default for RouteMetricSlots {
    fn default() -> Self {
        Self {
            methods: std::array::from_fn(|_| OnceLock::new()),
            upstream_errors: OnceLock::new(),
            short_circuits: OnceLock::new(),
        }
    }
}

impl RouteMetricSlots {
    fn method_slot(&self, method_idx: usize) -> &MethodMetricSlot {
        self.methods[method_idx].get_or_init(|| Box::new(MethodMetricSlot::default()))
    }
}

/// 路由级惰性 Prometheus 指标句柄缓存。
///
/// # 设计原理（Why）
/// 1. 避免在编译期为 100 万条冷路由预注册 `路由 × 方法 × 状态码` 笛卡尔积指标，
///    冷路由未命中前仅占用一个 `Arc` 指针大小且零指标注册；
/// 2. 热点路由在首次实际命中某个 `(method, status)` 时通过 `OnceLock` 绑定并缓存句柄，
///    后续请求直接无锁原子计数，彻底消除热路径 `with_label_values` 的 `RwLock` 与哈希查找；
/// 3. 槽位按方法、上游错误、短路维度分层惰性分配，避免首次命中即分配全量槽位表。
#[derive(Clone, Default)]
pub struct RouteMetricCache {
    slots: Arc<OnceLock<Box<RouteMetricSlots>>>,
}

impl RouteMetricCache {
    /// 记录一次路由请求计数（高频组合走无锁预绑定槽位，冷门状态码回退到动态分片查找）。
    #[inline]
    pub(crate) fn record_request(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        method: &str,
        status: u16,
    ) {
        let (method_idx, method_label) = method_slot_index(method);
        if let Some((status_idx, status_label)) = common_status_slot(status) {
            let slots = self.slots.get_or_init(Box::default);
            let counter = slots.method_slot(method_idx).statuses[status_idx]
                .get_or_init(|| metrics.request_counter(route, method_label, status_label));
            counter.inc();
        } else {
            let status_label = metric_status_label(status);
            metrics
                .request_counter(route, metric_method_label(method), status_label)
                .inc();
        }
    }

    /// 记录一次路由请求耗时分布（按方法缓存分片直方图句柄，观测零锁）。
    #[inline]
    pub(crate) fn observe_duration(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        method: &str,
        elapsed: f64,
    ) {
        let (method_idx, method_label) = method_slot_index(method);
        let slots = self.slots.get_or_init(Box::default);
        let histogram = slots
            .method_slot(method_idx)
            .duration
            .get_or_init(|| metrics.request_histogram(route, method_label));
        histogram.observe(elapsed);
    }

    /// 记录一次路由/未命中路径短路指标（高频 `(source, status)` 走固定 `OnceLock` 槽位，零锁零哈希）。
    #[inline]
    pub(crate) fn record_short_circuit(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        source: &str,
        status: u16,
    ) {
        if let Some((slot_idx, source_label, status_label)) = short_circuit_slot(source, status) {
            let slots = self.slots.get_or_init(Box::default);
            let table = slots
                .short_circuits
                .get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
            let counter = table[slot_idx].get_or_init(|| {
                metrics.plugin_short_circuits.with_label_values(&[
                    route,
                    source_label,
                    status_label,
                ])
            });
            counter.inc();
        } else {
            let status_label = metric_status_label(status);
            metrics
                .plugin_short_circuits
                .with_label_values(&[route, source, status_label])
                .inc();
        }
    }

    /// 记录一次上游代理错误指标（固定 4 类错误全部走 `OnceLock` 槽位，零锁零哈希）。
    #[inline]
    pub(crate) fn record_upstream_error(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        error_type: &str,
    ) {
        if let Some((slot_idx, error_label)) = upstream_error_slot(error_type) {
            let slots = self.slots.get_or_init(Box::default);
            let table = slots
                .upstream_errors
                .get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
            let counter = table[slot_idx].get_or_init(|| {
                metrics
                    .upstream_errors
                    .with_label_values(&[route, error_label])
            });
            counter.inc();
        } else {
            metrics
                .upstream_errors
                .with_label_values(&[route, error_type])
                .inc();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_registries_are_instance_scoped() {
        let first = GatewayMetrics::new().expect("指标应创建成功");
        let second = GatewayMetrics::new().expect("指标应创建成功");
        first.request_counter("r", "GET", "200").inc();
        assert_eq!(first.requests.get_value(&["r", "GET", "200"]), 1);
        assert_eq!(second.requests.get_value(&["r", "GET", "200"]), 0);
    }

    #[test]
    fn route_metric_cache_records_and_observes() {
        let metrics = GatewayMetrics::new().expect("指标应创建成功");
        metrics.upstream_connections_counter(true).inc();
        metrics.upstream_connections_counter(false).inc();
        assert_eq!(metrics.upstream_connections_counter(true).get(), 1);
        assert_eq!(metrics.upstream_connections_counter(false).get(), 1);

        let cache = RouteMetricCache::default();
        cache.record_request(&metrics, "route-a", "GET", 200);
        cache.record_request(&metrics, "route-a", "GET", 200);
        cache.record_request(&metrics, "route-a", "POST", 418);
        cache.observe_duration(&metrics, "route-a", "GET", 0.012);
        cache.record_short_circuit(&metrics, "route-a", "RateLimit", 429);
        cache.record_upstream_error(&metrics, "route-a", "upstream_timeout");
        metrics
            .unmatched_metrics
            .record_short_circuit(&metrics, "unmatched", "Router", 404);
        metrics
            .unmatched_metrics
            .record_request(&metrics, "unmatched", "GET", 404);

        assert_eq!(metrics.requests.get_value(&["route-a", "GET", "200"]), 2);
        assert_eq!(metrics.requests.get_value(&["route-a", "POST", "4xx"]), 1);
        assert_eq!(
            metrics.request_duration.sample_count(&["route-a", "GET"]),
            1
        );
        assert_eq!(
            metrics
                .plugin_short_circuits
                .with_label_values(&["route-a", "RateLimit", "429"])
                .get(),
            1
        );
        assert_eq!(
            metrics
                .upstream_errors
                .with_label_values(&["route-a", "upstream_timeout"])
                .get(),
            1
        );
        assert_eq!(
            metrics
                .plugin_short_circuits
                .with_label_values(&["unmatched", "Router", "404"])
                .get(),
            1
        );
        assert_eq!(metrics.requests.get_value(&["unmatched", "GET", "404"]), 1);
    }

    #[test]
    fn route_metric_cache_allocates_slots_lazily_by_dimension() {
        let metrics = GatewayMetrics::new().expect("指标应创建成功");
        let cache = RouteMetricCache::default();
        cache.record_request(&metrics, "route-a", "GET", 200);

        let slots = cache.slots.get().expect("首次记录后应初始化根槽位");
        assert!(slots.methods[0].get().is_some(), "GET 方法槽位应按需分配");
        assert!(slots.methods[1].get().is_none(), "未命中的方法槽位不得分配");
        assert!(slots.upstream_errors.get().is_none());
        assert!(slots.short_circuits.get().is_none());

        cache.record_short_circuit(&metrics, "route-a", "RateLimit", 429);
        assert!(slots.short_circuits.get().is_some());
        assert!(slots.upstream_errors.get().is_none());
    }
}
