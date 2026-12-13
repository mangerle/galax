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
    Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Registry,
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};

use crate::proxy::metrics_labels::{metric_method_label, metric_status_label};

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
    /// 当前已应用实例内本地修订号。
    pub(crate) applied_local_revision: IntGauge,
    /// 当前 WebSocket 活跃连接数。
    pub(crate) ws_active_connections: IntGauge,
    /// 预绑定的上游连接复用计数器（避免热路径 `with_label_values` 哈希与读锁）。
    pub(crate) upstream_connections_reused: IntCounter,
    /// 预绑定的上游新建连接计数器（避免热路径 `with_label_values` 哈希与读锁）。
    pub(crate) upstream_connections_new: IntCounter,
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
        let upstream_connections = register_int_counter_vec_with_registry!(
            "galax_upstream_connections_total",
            "上游连接建立与连接池复用总数",
            &["reused"],
            &registry
        )?;
        let upstream_connections_reused = upstream_connections.with_label_values(&["true"]);
        let upstream_connections_new = upstream_connections.with_label_values(&["false"]);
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
            applied_local_revision,
            ws_active_connections,
            upstream_connections_reused,
            upstream_connections_new,
            mcp_requests,
            mcp_tool_calls,
            mcp_tool_call_duration,
            mcp_active_sessions,
            mcp_sse_dropped,
        })
    }

    /// 将无符号实例内本地修订号安全转换为 Prometheus 有符号 gauge。
    pub(crate) fn set_applied_local_revision(&self, local_revision: u64) {
        self.applied_local_revision
            .set(i64::try_from(local_revision).unwrap_or(i64::MAX));
    }

    /// 获取预绑定的上游连接复用/新建计数器，热路径零锁零哈希。
    #[inline]
    pub(crate) fn upstream_connections_counter(&self, reused: bool) -> &IntCounter {
        if reused {
            &self.upstream_connections_reused
        } else {
            &self.upstream_connections_new
        }
    }
}

/// 路由级高频状态码静态槽位数量。
const COMMON_STATUS_COUNT: usize = 13;
/// 路由级 HTTP 方法静态槽位数量（9 个标准方法 + 1 个 `other` 兜底）。
const METHOD_SLOT_COUNT: usize = 10;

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
        204 => Some((2, "204")),
        304 => Some((3, "304")),
        400 => Some((4, "400")),
        401 => Some((5, "401")),
        403 => Some((6, "403")),
        404 => Some((7, "404")),
        429 => Some((8, "429")),
        500 => Some((9, "500")),
        502 => Some((10, "502")),
        503 => Some((11, "503")),
        504 => Some((12, "504")),
        _ => None,
    }
}

/// 单个 HTTP 方法下的预绑定指标槽位。
#[derive(Default)]
struct MethodMetricSlot {
    duration: OnceLock<Histogram>,
    statuses: [OnceLock<IntCounter>; COMMON_STATUS_COUNT],
}

/// 单条路由全方法惰性指标槽位表。
struct RouteMetricSlots {
    methods: [MethodMetricSlot; METHOD_SLOT_COUNT],
}

impl Default for RouteMetricSlots {
    fn default() -> Self {
        Self {
            methods: std::array::from_fn(|_| MethodMetricSlot::default()),
        }
    }
}

/// 路由级惰性 Prometheus 指标句柄缓存。
///
/// # 设计原理（Why）
/// 1. 避免在编译期为 100 万条冷路由预注册 `路由 × 方法 × 状态码` 笛卡尔积指标，
///    冷路由未命中前仅占用一个 `Arc` 指针大小且零指标注册；
/// 2. 热点路由在首次实际命中某个 `(method, status)` 时通过 `OnceLock` 绑定并缓存句柄，
///    后续请求直接无锁原子计数，彻底消除热路径 `with_label_values` 的 `RwLock` 与哈希查找。
#[derive(Clone, Default)]
pub struct RouteMetricCache {
    slots: Arc<OnceLock<Box<RouteMetricSlots>>>,
}

impl RouteMetricCache {
    /// 记录一次路由请求计数（高频组合走无锁预绑定槽位，冷门状态码回退到动态查找）。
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
            let counter = slots.methods[method_idx].statuses[status_idx].get_or_init(|| {
                metrics
                    .requests
                    .with_label_values(&[route, method_label, status_label])
            });
            counter.inc();
        } else {
            let status_label = metric_status_label(status);
            metrics
                .requests
                .with_label_values(&[route, metric_method_label(method), status_label])
                .inc();
        }
    }

    /// 记录一次路由请求耗时分布（按方法缓存 `Histogram` 句柄）。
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
        let histogram = slots.methods[method_idx].duration.get_or_init(|| {
            metrics
                .request_duration
                .with_label_values(&[route, method_label])
        });
        histogram.observe(elapsed);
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

        assert_eq!(
            metrics
                .requests
                .with_label_values(&["route-a", "GET", "200"])
                .get(),
            2
        );
        assert_eq!(
            metrics
                .requests
                .with_label_values(&["route-a", "POST", "4xx"])
                .get(),
            1
        );
        assert_eq!(
            metrics
                .request_duration
                .with_label_values(&["route-a", "GET"])
                .get_sample_count(),
            1
        );
    }
}
