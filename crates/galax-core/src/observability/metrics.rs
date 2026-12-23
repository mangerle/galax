//! 网关实例级 Prometheus 指标。
//!
//! 每个网关拥有独立 `Registry`，指标计数不再通过进程级静态单例跨实例共享。
//! `/metrics` 端点同时收集 Pingora 全局指标与本网关 registry，支持同进程多网关和
//! 并行测试互不串台。
//!
//! 标签基数原则：仅使用受控标签（route / method / status / error_type / plugin）；
//! 严禁使用 path / client_ip / request_id / upstream_instance_ip 等高基数维度。

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use prometheus::{
    HistogramVec, IntCounter, IntCounterVec, IntGauge, Registry,
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_vec_with_registry,
    register_int_gauge_with_registry,
};

use crate::route_metrics::{RouteMetricsEntry, RouteMetricsStore};
use crate::sharded_metrics::{
    ShardedBoolCounterVec, ShardedCounter, ShardedIntCounter, ShardedIntGauge,
};

/// 单个网关实例的 Prometheus 指标集合。
pub(crate) struct GatewayMetrics {
    /// 本网关独立注册表，供管理端点完整 gather。
    pub(crate) registry: Registry,
    /// 路由级轻量可淘汰指标存储（请求计数、耗时直方图、上游错误与短路计数）。
    route_metrics: RouteMetricsStore,
    /// 路由未命中计数（分片无锁计数器）。
    pub(crate) route_match_failures: ShardedCounter,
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
    /// 插件单次执行耗时分布（按插件名、执行阶段与结果分类，严格低基数静态标签）。
    pub(crate) plugin_execution_duration: HistogramVec,
    /// PROXY protocol 入站拒绝计数（按协议层 `https`/`l4` 与原因分类）。
    pub(crate) proxy_protocol_rejections: IntCounterVec,
}

impl GatewayMetrics {
    /// 创建一组独立注册的网关指标。
    ///
    /// # Errors
    /// 指标名称、帮助文本或标签定义非法，或同一注册表内出现重名指标时返回错误。
    pub(crate) fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let route_metrics = RouteMetricsStore::new()?;
        registry.register(Box::new(route_metrics.clone()))?;
        let route_match_failures =
            ShardedCounter::new("galax_route_match_failures_total", "路由匹配失败(404)总数")?;
        registry.register(Box::new(route_match_failures.clone()))?;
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
        let plugin_execution_duration = register_histogram_vec_with_registry!(
            "galax_plugin_execution_duration_seconds",
            "插件单次执行耗时分布(秒)",
            &["plugin", "phase", "outcome"],
            vec![
                0.00001, 0.00005, 0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5
            ],
            &registry
        )?;
        let proxy_protocol_rejections = register_int_counter_vec_with_registry!(
            "galax_proxy_protocol_rejections_total",
            "PROXY protocol 入站连接拒绝总数",
            &["layer", "reason"],
            &registry
        )?;

        Ok(Self {
            registry,
            route_metrics,
            route_match_failures,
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
            plugin_execution_duration,
            proxy_protocol_rejections,
        })
    }

    /// 将无符号实例内本地修订号安全转换为 Prometheus 有符号 gauge。
    pub(crate) fn set_applied_local_revision(&self, local_revision: u64) {
        self.applied_local_revision
            .set(i64::try_from(local_revision).unwrap_or(i64::MAX));
    }

    /// 原子更新当前代际活跃路由集合并淘汰已删除路由的指标条目。
    pub(crate) fn retain_route_ids(&self, active_routes: HashSet<Arc<str>>) {
        self.route_metrics.retain_route_ids(active_routes);
    }

    /// 记录一次插件阶段执行耗时与结果（仅接受静态低基数标签）。
    #[inline]
    pub(crate) fn observe_plugin_execution(
        &self,
        plugin: &'static str,
        phase: &'static str,
        outcome: &'static str,
        elapsed: Duration,
    ) {
        self.plugin_execution_duration
            .with_label_values(&[plugin, phase, outcome])
            .observe(elapsed.as_secs_f64());
    }

    /// 记录一次入站 PROXY protocol 拒绝事件。
    #[inline]
    pub(crate) fn record_proxy_protocol_rejection(
        &self,
        layer: &'static str,
        reason: &'static str,
    ) {
        self.proxy_protocol_rejections
            .with_label_values(&[layer, reason])
            .inc();
    }

    /// 获取预绑定的上游连接复用/新建分片计数器，热路径零锁、零哈希、零伪共享。
    #[inline]
    pub(crate) fn upstream_connections_counter(&self, reused: bool) -> &ShardedIntCounter {
        self.upstream_connections.counter(reused)
    }

    #[inline]
    fn try_route_entry(&self, route: &str) -> Option<Arc<RouteMetricsEntry>> {
        self.route_metrics.try_entry(route)
    }

    #[cfg(test)]
    pub(crate) fn route_metric_entry_count(&self) -> usize {
        self.route_metrics.route_entry_count()
    }
}

/// 路由级指标条目缓存。
///
/// # 设计原理（Why）
/// 每条编译期路由通过 `OnceLock<Option<Arc<RouteMetricsEntry>>>` 在首次实际写入指标时
/// 向 [`RouteMetricsStore`] 申请条目：store 在同一把锁内校验当前活跃路由集合与登记条目，
/// 已删除路由返回 `None` 并由缓存记住，不再访问全局表。后续请求直接读取缓存指针执行
/// 纯原子递增，热路径零锁零哈希；未命中过指标的路由不产生全局条目，旧代际在途请求也不会
/// 将已删路由重新插回全局表。
#[derive(Clone, Default)]
pub struct RouteMetricCache {
    entry: Arc<OnceLock<Option<Arc<RouteMetricsEntry>>>>,
}

impl RouteMetricCache {
    #[inline]
    fn resolve<'a>(
        &'a self,
        metrics: &GatewayMetrics,
        route: &str,
    ) -> Option<&'a Arc<RouteMetricsEntry>> {
        self.entry
            .get_or_init(|| metrics.try_route_entry(route))
            .as_ref()
    }

    /// 记录一次路由请求计数。
    #[inline]
    pub(crate) fn record_request(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        method: &str,
        status: u16,
    ) {
        if let Some(entry) = self.resolve(metrics, route) {
            entry.record_request(method, status);
        }
    }

    /// 记录一次路由请求耗时分布。
    #[inline]
    pub(crate) fn observe_duration(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        method: &str,
        elapsed: Duration,
    ) {
        if let Some(entry) = self.resolve(metrics, route) {
            entry.observe_duration(method, elapsed);
        }
    }

    /// 记录一次路由/未命中路径短路指标。
    #[inline]
    pub(crate) fn record_short_circuit(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        source: &'static str,
        status: u16,
    ) {
        if let Some(entry) = self.resolve(metrics, route) {
            entry.record_short_circuit(source, status);
        }
    }

    /// 记录一次上游代理错误指标。
    #[inline]
    pub(crate) fn record_upstream_error(
        &self,
        metrics: &GatewayMetrics,
        route: &str,
        error_type: &'static str,
    ) {
        if let Some(entry) = self.resolve(metrics, route) {
            entry.record_upstream_error(error_type);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::proto::MetricFamily;

    fn counter_value(
        families: &[MetricFamily],
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<u64> {
        let family = families.iter().find(|family| family.get_name() == name)?;
        family.get_metric().iter().find_map(|metric| {
            let matched = labels.iter().all(|(expected_name, expected_value)| {
                metric.get_label().iter().any(|label| {
                    label.get_name() == *expected_name && label.get_value() == *expected_value
                })
            });
            matched.then(|| metric.get_counter().get_value() as u64)
        })
    }

    fn histogram_count(
        families: &[MetricFamily],
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<u64> {
        let family = families.iter().find(|family| family.get_name() == name)?;
        family.get_metric().iter().find_map(|metric| {
            let matched = labels.iter().all(|(expected_name, expected_value)| {
                metric.get_label().iter().any(|label| {
                    label.get_name() == *expected_name && label.get_value() == *expected_value
                })
            });
            matched.then(|| metric.get_histogram().get_sample_count())
        })
    }

    #[test]
    fn metrics_registries_are_instance_scoped() {
        let first = GatewayMetrics::new().expect("指标应创建成功");
        let second = GatewayMetrics::new().expect("指标应创建成功");
        first
            .unmatched_metrics
            .record_request(&first, "r", "GET", 200);
        let first_families = first.registry.gather();
        let second_families = second.registry.gather();
        assert_eq!(
            counter_value(
                &first_families,
                "galax_requests_total",
                &[("route", "r"), ("method", "GET"), ("status", "200")]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &second_families,
                "galax_requests_total",
                &[("route", "r"), ("method", "GET"), ("status", "200")]
            ),
            None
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
        cache.observe_duration(&metrics, "route-a", "GET", Duration::from_millis(12));
        cache.record_short_circuit(&metrics, "route-a", "RateLimit", 429);
        cache.record_upstream_error(&metrics, "route-a", "upstream_timeout");
        metrics
            .unmatched_metrics
            .record_short_circuit(&metrics, "unmatched", "Router", 404);
        metrics
            .unmatched_metrics
            .record_request(&metrics, "unmatched", "GET", 404);

        let families = metrics.registry.gather();
        assert_eq!(
            counter_value(
                &families,
                "galax_requests_total",
                &[("route", "route-a"), ("method", "GET"), ("status", "200")]
            ),
            Some(2)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_requests_total",
                &[("route", "route-a"), ("method", "POST"), ("status", "4xx")]
            ),
            Some(1)
        );
        assert_eq!(
            histogram_count(
                &families,
                "galax_request_duration_seconds",
                &[("route", "route-a"), ("method", "GET")]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_plugin_short_circuits_total",
                &[
                    ("route", "route-a"),
                    ("plugin", "RateLimit"),
                    ("status", "429")
                ]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_upstream_errors_total",
                &[("route", "route-a"), ("error_type", "upstream_timeout")]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_plugin_short_circuits_total",
                &[
                    ("route", "unmatched"),
                    ("plugin", "Router"),
                    ("status", "404")
                ]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_requests_total",
                &[("route", "unmatched"), ("method", "GET"), ("status", "404")]
            ),
            Some(1)
        );
    }

    #[test]
    fn route_metric_cache_evicts_removed_routes_by_generation() {
        let metrics = GatewayMetrics::new().expect("指标应创建成功");
        let route_a = RouteMetricCache::default();
        let route_b = RouteMetricCache::default();
        let unbound_removed = RouteMetricCache::default();
        route_a.record_request(&metrics, "route-a", "GET", 200);
        route_b.record_request(&metrics, "route-b", "GET", 200);
        assert_eq!(metrics.route_metric_entry_count(), 2);

        let active = HashSet::from([Arc::<str>::from("route-a")]);
        metrics.retain_route_ids(active);
        assert_eq!(metrics.route_metric_entry_count(), 1);

        // 旧代际已解析缓存的在途请求在淘汰后继续写入，不得把已删路由重新插回全局表
        route_b.record_request(&metrics, "route-b", "GET", 200);
        assert_eq!(metrics.route_metric_entry_count(), 1);
        // 旧代际尚未初始化缓存的在途请求在淘汰后首次写入，同样不得复活已删路由
        unbound_removed.record_request(&metrics, "route-c", "GET", 200);
        assert_eq!(metrics.route_metric_entry_count(), 1);
        // 路由重新加入当前代际后，新编译路由的新缓存可正常建立指标条目
        metrics.retain_route_ids(HashSet::from([
            Arc::<str>::from("route-a"),
            Arc::<str>::from("route-c"),
        ]));
        let readded_route_c = RouteMetricCache::default();
        readded_route_c.record_request(&metrics, "route-c", "GET", 200);
        assert_eq!(metrics.route_metric_entry_count(), 2);

        let families = metrics.registry.gather();
        assert_eq!(
            counter_value(
                &families,
                "galax_requests_total",
                &[("route", "route-a"), ("method", "GET"), ("status", "200")]
            ),
            Some(1)
        );
        assert_eq!(
            counter_value(
                &families,
                "galax_requests_total",
                &[("route", "route-b"), ("method", "GET"), ("status", "200")]
            ),
            None
        );
    }
}
