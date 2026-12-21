//! 路由级轻量化可淘汰指标存储。
//!
//! # 设计原理（Why）
//! 历史实现将 `ShardedLabeledCounterVec` / `ShardedLabeledHistogramVec`（每个标签组合
//! 固定占用 8 KiB / 2 KiB 的 128B 对齐分片）直接套在按路由展开的标签维度上，且内部
//! `DashMap` 永不回收：万级路由即产生百 MiB 级常驻内存，十万级路由直接超过 GiB 并持续
//! 泄漏。本模块改为按路由维护轻量原子结构：
//! - 每条命中路由惰性分配其实际使用的方法槽位，方法槽位内联 40 个状态计数原子与
//!   11 桶轻量直方图（约 350 字节），避免分片放大；
//! - 上游错误与插件短路来源使用惰性键值计数表，彻底移除对具体内置插件名的硬编码映射；
//! - 所有路由条目在首次实际写入指标时惰性登记到 [`RouteMetricsStore`]，控制面提交新代际后
//!   在同一把锁内原子更新活跃路由集合并淘汰已删除路由；数据面请求热路径命中每条路由
//!   首次解析后缓存的指针，仅原子递增，零锁零哈希，且未命中过的路由不产生条目。
//!
//! # 代价与局限（Trade-offs）
//! 路由级请求与耗时指标不再做 64 分片，单条超热点路由的多核同时写入会退化为单一
//! 缓存行原子操作；实测与容量权衡下，避免高基数路由内存爆炸优先于单路由分片收益，
//! 仅对 `active_requests`、`upstream_connections`、`route_match_failures` 等全局单点
//! 高频指标保留分片原语。路由条目仅在首次写入时登记，抓取与代际淘汰通过单把读写锁
//! 协调；锁不进入每请求热路径。

use std::hash::Hash;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use prometheus::core::{Collector, Desc};
use prometheus::proto::{Bucket, Counter, Histogram, LabelPair, Metric, MetricFamily, MetricType};
use std::collections::{HashMap, HashSet};

const REQUESTS_NAME: &str = "galax_requests_total";
const REQUESTS_HELP: &str = "网关处理的请求总数(含短路与代理错误)";
const DURATION_NAME: &str = "galax_request_duration_seconds";
const DURATION_HELP: &str = "请求端到端耗时分布(秒)";
const UPSTREAM_ERROR_NAME: &str = "galax_upstream_errors_total";
const UPSTREAM_ERROR_HELP: &str = "上游代理错误总数(连接失败/无实例/内部错误)";
const SHORT_CIRCUIT_NAME: &str = "galax_plugin_short_circuits_total";
const SHORT_CIRCUIT_HELP: &str = "插件短路拦截请求数";

/// HTTP 方法静态槽位标签（索引与 [`method_slot_index`] 一一对应）。
const METHOD_LABELS: [&str; 10] = [
    "GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "TRACE", "CONNECT", "other",
];
/// HTTP 状态码静态槽位标签（显式状态码 + 区间聚合兜底）。
const STATUS_LABELS: [&str; 40] = [
    "100", "101", "200", "201", "202", "204", "206", "301", "302", "304", "307", "308", "400",
    "401", "403", "404", "405", "408", "409", "410", "411", "412", "413", "414", "415", "416",
    "422", "429", "499", "500", "501", "502", "503", "504", "505", "2xx", "3xx", "4xx", "5xx",
    "other",
];
const METHOD_SLOT_COUNT: usize = METHOD_LABELS.len();
const STATUS_SLOT_COUNT: usize = STATUS_LABELS.len();

/// 请求耗时直方图桶边界（秒），与控制台展示口径保持一致。
const REQUEST_DURATION_BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const REQUEST_DURATION_BUCKET_COUNT: usize = REQUEST_DURATION_BOUNDS.len();
const NANOS_PER_SEC: f64 = 1_000_000_000.0;

/// 网关内核固定的上游错误类型静态槽位（闭集，零锁零哈希）。
const UPSTREAM_ERROR_LABELS: [&str; 6] = [
    "connect_upstream_failed",
    "no_available_instance",
    "upstream_timeout",
    "internal_error",
    "static_stream_error",
    "other",
];
const UPSTREAM_ERROR_SLOT_COUNT: usize = UPSTREAM_ERROR_LABELS.len();

#[inline]
fn upstream_error_slot_index(error_type: &str) -> usize {
    match error_type {
        "connect_upstream_failed" => 0,
        "no_available_instance" => 1,
        "upstream_timeout" => 2,
        "internal_error" => 3,
        "static_stream_error" => 4,
        _ => 5,
    }
}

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

/// 将 HTTP 状态码映射为静态槽位索引与降基数标签名（未列出的状态码按百位区间聚合）。
#[inline]
fn status_slot_index(status: u16) -> (usize, &'static str) {
    match status {
        100 => (0, "100"),
        101 => (1, "101"),
        200 => (2, "200"),
        201 => (3, "201"),
        202 => (4, "202"),
        204 => (5, "204"),
        206 => (6, "206"),
        301 => (7, "301"),
        302 => (8, "302"),
        304 => (9, "304"),
        307 => (10, "307"),
        308 => (11, "308"),
        400 => (12, "400"),
        401 => (13, "401"),
        403 => (14, "403"),
        404 => (15, "404"),
        405 => (16, "405"),
        408 => (17, "408"),
        409 => (18, "409"),
        410 => (19, "410"),
        411 => (20, "411"),
        412 => (21, "412"),
        413 => (22, "413"),
        414 => (23, "414"),
        415 => (24, "415"),
        416 => (25, "416"),
        422 => (26, "422"),
        429 => (27, "429"),
        499 => (28, "499"),
        500 => (29, "500"),
        501 => (30, "501"),
        502 => (31, "502"),
        503 => (32, "503"),
        504 => (33, "504"),
        505 => (34, "505"),
        other if (200..=299).contains(&other) => (35, "2xx"),
        other if (300..=399).contains(&other) => (36, "3xx"),
        other if (400..=499).contains(&other) => (37, "4xx"),
        other if (500..=599).contains(&other) => (38, "5xx"),
        _ => (39, "other"),
    }
}

/// 单方法下的轻量请求计数与耗时直方图。
struct RequestMethodMetrics {
    status_counts: [AtomicU64; STATUS_SLOT_COUNT],
    buckets: [AtomicU64; REQUEST_DURATION_BUCKET_COUNT],
    count: AtomicU64,
    /// 请求耗时累计纳秒数：单条 `fetch_add` 替代浮点 CAS 自旋循环，消除热点路由自旋争用。
    ///
    /// 由 [`Duration::as_nanos`] 直接转整数累计，避免浮点截断；`u64` 纳秒累计理论上约
    /// 584 年才会回绕，网关单路由/方法生命周期内可视为不会发生。
    sum_nanos: AtomicU64,
}

impl RequestMethodMetrics {
    fn new() -> Self {
        Self {
            status_counts: std::array::from_fn(|_| AtomicU64::new(0)),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_nanos: AtomicU64::new(0),
        }
    }

    #[inline]
    fn record_request(&self, status_idx: usize) {
        self.status_counts[status_idx].fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn observe(&self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        if let Some(bucket_idx) = REQUEST_DURATION_BOUNDS
            .iter()
            .position(|bound| seconds <= *bound)
        {
            self.buckets[bucket_idx].fetch_add(1, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.sum_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    fn snapshot(&self) -> Histogram {
        let mut cumulative = 0u64;
        let mut proto_buckets = Vec::with_capacity(REQUEST_DURATION_BUCKET_COUNT);
        for (idx, bound) in REQUEST_DURATION_BOUNDS.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.buckets[idx].load(Ordering::Relaxed));
            let mut bucket = Bucket::default();
            bucket.set_cumulative_count(cumulative);
            bucket.set_upper_bound(*bound);
            proto_buckets.push(bucket);
        }
        let mut histogram = Histogram::default();
        histogram.set_sample_count(self.count.load(Ordering::Relaxed));
        histogram.set_sample_sum(self.sum_nanos.load(Ordering::Relaxed) as f64 / NANOS_PER_SEC);
        histogram.set_bucket(proto_buckets.into());
        histogram
    }
}

/// 低基数静态标签键值计数表（仅在短路真实发生时惰性创建，直接内联 `AtomicU64` 无多余 `Arc`）。
///
/// 实测 release 模式 8 线程同键并发约 125 ns/op（同键原子下界约 15 ns/op），绝对差约
/// 110 ns，远低于短路响应写回与日志成本；普通请求热路径 `record_request` 仍约 15 ns/op。
/// 当前保持简单读写锁实现，若后续压测表明短路风暴下该占比显著再引入无锁快槽。
struct CounterTable<K: Copy + Eq + Hash> {
    entries: RwLock<HashMap<K, AtomicU64>>,
}

impl<K: Copy + Eq + Hash> Default for CounterTable<K> {
    fn default() -> Self {
        Self {
            entries: RwLock::new(HashMap::with_capacity(4)),
        }
    }
}

impl<K: Copy + Eq + Hash> CounterTable<K> {
    #[inline]
    fn inc(&self, key: K) {
        if let Some(counter) = self.entries.read().get(&key) {
            counter.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut entries = self.entries.write();
        entries
            .entry(key)
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> Vec<(K, u64)> {
        self.entries
            .read()
            .iter()
            .map(|(key, counter)| (*key, counter.load(Ordering::Relaxed)))
            .collect()
    }
}

/// 短路来源与状态码标签键。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ShortCircuitKey {
    source: &'static str,
    status: &'static str,
}

/// 单条路由首次命中后惰性分配的内部指标主体。
#[derive(Default)]
struct RouteMetricsInner {
    methods: [OnceLock<Box<RequestMethodMetrics>>; METHOD_SLOT_COUNT],
    upstream_errors: [AtomicU64; UPSTREAM_ERROR_SLOT_COUNT],
    short_circuits: OnceLock<CounterTable<ShortCircuitKey>>,
}

/// 单条路由的惰性指标集合。
///
/// 外层仅持有一个 `OnceLock<Box<RouteMetricsInner>>`（未命中路由仅占 1 个指针，零堆分配），
/// 因此可在代际提交期直接预绑定至 `CompiledRoute`，既消除热路径 `DashMap` 查表，又彻底
/// 避免旧代际在途请求在 `retain_route_ids` 之后把已删路由重新插回全局表。
#[derive(Default)]
pub(crate) struct RouteMetricsEntry {
    inner: OnceLock<Box<RouteMetricsInner>>,
}

impl RouteMetricsEntry {
    #[inline]
    fn inner(&self) -> &RouteMetricsInner {
        self.inner
            .get_or_init(|| Box::new(RouteMetricsInner::default()))
    }

    #[inline]
    fn method_metrics(&self, method_idx: usize) -> &RequestMethodMetrics {
        self.inner().methods[method_idx].get_or_init(|| Box::new(RequestMethodMetrics::new()))
    }

    /// 记录一次请求计数。
    #[inline]
    pub(crate) fn record_request(&self, method: &str, status: u16) {
        let (method_idx, _) = method_slot_index(method);
        let (status_idx, _) = status_slot_index(status);
        self.method_metrics(method_idx).record_request(status_idx);
    }

    /// 观测一次请求耗时。
    #[inline]
    pub(crate) fn observe_duration(&self, method: &str, elapsed: Duration) {
        let (method_idx, _) = method_slot_index(method);
        self.method_metrics(method_idx).observe(elapsed);
    }

    /// 记录一次网关/插件短路计数。
    #[inline]
    pub(crate) fn record_short_circuit(&self, source: &'static str, status: u16) {
        let (_, status_label) = status_slot_index(status);
        self.inner()
            .short_circuits
            .get_or_init(CounterTable::default)
            .inc(ShortCircuitKey {
                source,
                status: status_label,
            });
    }

    /// 记录一次上游代理错误计数（闭集固定槽位，零锁零哈希）。
    #[inline]
    pub(crate) fn record_upstream_error(&self, error_type: &'static str) {
        let idx = upstream_error_slot_index(error_type);
        self.inner().upstream_errors[idx].fetch_add(1, Ordering::Relaxed);
    }

    fn collect_requests(&self, route: &str, out: &mut Vec<Metric>) {
        let Some(inner) = self.inner.get() else {
            return;
        };
        for (method_idx, method) in inner.methods.iter().enumerate() {
            let Some(metrics) = method.get().map(|boxed| boxed.as_ref()) else {
                continue;
            };
            for (status_idx, status_label) in STATUS_LABELS.iter().enumerate() {
                let value = metrics.status_counts[status_idx].load(Ordering::Relaxed);
                if value == 0 {
                    continue;
                }
                let mut counter = Counter::default();
                counter.set_value(value as f64);
                let mut metric = Metric::default();
                metric.set_label(
                    vec![
                        label_pair("route", route),
                        label_pair("method", METHOD_LABELS[method_idx]),
                        label_pair("status", status_label),
                    ]
                    .into(),
                );
                metric.set_counter(counter);
                out.push(metric);
            }
        }
    }

    fn collect_durations(&self, route: &str, out: &mut Vec<Metric>) {
        let Some(inner) = self.inner.get() else {
            return;
        };
        for (method_idx, method) in inner.methods.iter().enumerate() {
            let Some(metrics) = method.get().map(|boxed| boxed.as_ref()) else {
                continue;
            };
            if metrics.count.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let mut metric = Metric::default();
            metric.set_label(
                vec![
                    label_pair("route", route),
                    label_pair("method", METHOD_LABELS[method_idx]),
                ]
                .into(),
            );
            metric.set_histogram(metrics.snapshot());
            out.push(metric);
        }
    }

    fn collect_upstream_errors(&self, route: &str, out: &mut Vec<Metric>) {
        let Some(inner) = self.inner.get() else {
            return;
        };
        for (idx, error_type) in UPSTREAM_ERROR_LABELS.iter().enumerate() {
            let value = inner.upstream_errors[idx].load(Ordering::Relaxed);
            if value == 0 {
                continue;
            }
            let mut counter = Counter::default();
            counter.set_value(value as f64);
            let mut metric = Metric::default();
            metric.set_label(
                vec![
                    label_pair("route", route),
                    label_pair("error_type", error_type),
                ]
                .into(),
            );
            metric.set_counter(counter);
            out.push(metric);
        }
    }

    fn collect_short_circuits(&self, route: &str, out: &mut Vec<Metric>) {
        let Some(inner) = self.inner.get() else {
            return;
        };
        let Some(table) = inner.short_circuits.get() else {
            return;
        };
        for (key, value) in table.snapshot() {
            let mut counter = Counter::default();
            counter.set_value(value as f64);
            let mut metric = Metric::default();
            metric.set_label(
                vec![
                    label_pair("route", route),
                    label_pair("plugin", key.source),
                    label_pair("status", key.status),
                ]
                .into(),
            );
            metric.set_counter(counter);
            out.push(metric);
        }
    }
}

fn label_pair(name: &str, value: &str) -> LabelPair {
    let mut pair = LabelPair::default();
    pair.set_name(name.to_string());
    pair.set_value(value.to_string());
    pair
}

fn build_family(
    name: &str,
    help: &str,
    metric_type: MetricType,
    metrics: Vec<Metric>,
) -> MetricFamily {
    let mut family = MetricFamily::default();
    family.set_name(name.to_string());
    family.set_help(help.to_string());
    family.set_field_type(metric_type);
    family.set_metric(metrics.into());
    family
}

impl RouteMetricsEntry {
    fn is_empty(&self) -> bool {
        let Some(inner) = self.inner.get() else {
            return true;
        };
        inner.methods.iter().all(|slot| {
            slot.get().is_none_or(|metrics| {
                metrics.count.load(Ordering::Relaxed) == 0
                    && metrics
                        .status_counts
                        .iter()
                        .all(|c| c.load(Ordering::Relaxed) == 0)
            })
        }) && inner
            .upstream_errors
            .iter()
            .all(|c| c.load(Ordering::Relaxed) == 0)
            && inner
                .short_circuits
                .get()
                .is_none_or(|table| table.entries.read().is_empty())
    }
}

#[derive(Default)]
struct RouteMetricsStoreState {
    /// 已登记的路由指标条目（仅包含实际写入过指标的路由）。
    entries: HashMap<String, Arc<RouteMetricsEntry>>,
    /// 当前代际活跃路由集合；`None` 表示尚未执行过代际淘汰，允许任意路由首次登记。
    active_routes: Option<HashSet<Arc<str>>>,
}

struct RouteMetricsStoreInner {
    state: RwLock<RouteMetricsStoreState>,
    requests_desc: Desc,
    duration_desc: Desc,
    upstream_error_desc: Desc,
    short_circuit_desc: Desc,
}

/// 路由级指标集中存储，实现 [`Collector`] 并在抓取期汇总为四组 Prometheus 指标族。
#[derive(Clone)]
pub(crate) struct RouteMetricsStore {
    inner: Arc<RouteMetricsStoreInner>,
}

impl RouteMetricsStore {
    /// 创建路由级指标存储并构造四项指标描述符。
    ///
    /// # Errors
    /// 指标名称、帮助文本或标签定义非法时返回 Prometheus 描述符错误。
    pub(crate) fn new() -> prometheus::Result<Self> {
        let build_desc = |name: &str, help: &str, labels: &[&str]| -> prometheus::Result<Desc> {
            Desc::new(
                name.to_string(),
                help.to_string(),
                labels.iter().map(|label| (*label).to_string()).collect(),
                HashMap::new(),
            )
        };
        let requests_desc =
            build_desc(REQUESTS_NAME, REQUESTS_HELP, &["route", "method", "status"])?;
        let duration_desc = build_desc(DURATION_NAME, DURATION_HELP, &["route", "method"])?;
        let upstream_error_desc = build_desc(
            UPSTREAM_ERROR_NAME,
            UPSTREAM_ERROR_HELP,
            &["route", "error_type"],
        )?;
        let short_circuit_desc = build_desc(
            SHORT_CIRCUIT_NAME,
            SHORT_CIRCUIT_HELP,
            &["route", "plugin", "status"],
        )?;
        Ok(Self {
            inner: Arc::new(RouteMetricsStoreInner {
                state: RwLock::new(RouteMetricsStoreState::default()),
                requests_desc,
                duration_desc,
                upstream_error_desc,
                short_circuit_desc,
            }),
        })
    }

    /// 尝试获取或惰性创建指定路由的指标条目。
    ///
    /// 当代际活跃路由集合已生效且 `route` 不在其中（`unmatched` 除外）时返回 `None`，
    /// 拒绝为已删除路由登记新条目；检查与插入在同一写锁内完成，杜绝旧代际未初始化缓存
    /// 在淘汰后把已删路由重新插回全局表的竞态。
    pub(crate) fn try_entry(&self, route: &str) -> Option<Arc<RouteMetricsEntry>> {
        {
            let state = self.inner.state.read();
            if let Some(existing) = state.entries.get(route) {
                return Some(Arc::clone(existing));
            }
            if let Some(active_routes) = state.active_routes.as_ref()
                && route != "unmatched"
                && !active_routes.contains(route)
            {
                return None;
            }
        }
        let mut state = self.inner.state.write();
        if let Some(existing) = state.entries.get(route) {
            return Some(Arc::clone(existing));
        }
        if let Some(active_routes) = state.active_routes.as_ref()
            && route != "unmatched"
            && !active_routes.contains(route)
        {
            return None;
        }
        let entry = Arc::new(RouteMetricsEntry::default());
        state.entries.insert(route.to_string(), Arc::clone(&entry));
        Some(entry)
    }

    /// 原子更新活跃路由集合并淘汰已删除路由的指标条目，始终保留 `unmatched` 槽位。
    pub(crate) fn retain_route_ids(&self, active_routes: HashSet<Arc<str>>) {
        let mut state = self.inner.state.write();
        state
            .entries
            .retain(|route, _| route == "unmatched" || active_routes.contains(route.as_str()));
        state.active_routes = Some(active_routes);
    }

    /// 统计当前登记的路由指标条目数量（供测试验证淘汰效果）。
    #[cfg(test)]
    pub(crate) fn route_entry_count(&self) -> usize {
        self.inner.state.read().entries.len()
    }
}

impl Collector for RouteMetricsStore {
    fn desc(&self) -> Vec<&Desc> {
        vec![
            &self.inner.requests_desc,
            &self.inner.duration_desc,
            &self.inner.upstream_error_desc,
            &self.inner.short_circuit_desc,
        ]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let state = self.inner.state.read();
        let mut requests = Vec::new();
        let mut durations = Vec::new();
        let mut upstream_errors = Vec::new();
        let mut short_circuits = Vec::new();
        for (route, entry) in state.entries.iter() {
            if entry.is_empty() {
                continue;
            }
            entry.collect_requests(route, &mut requests);
            entry.collect_durations(route, &mut durations);
            entry.collect_upstream_errors(route, &mut upstream_errors);
            entry.collect_short_circuits(route, &mut short_circuits);
        }
        vec![
            build_family(REQUESTS_NAME, REQUESTS_HELP, MetricType::COUNTER, requests),
            build_family(
                DURATION_NAME,
                DURATION_HELP,
                MetricType::HISTOGRAM,
                durations,
            ),
            build_family(
                UPSTREAM_ERROR_NAME,
                UPSTREAM_ERROR_HELP,
                MetricType::COUNTER,
                upstream_errors,
            ),
            build_family(
                SHORT_CIRCUIT_NAME,
                SHORT_CIRCUIT_HELP,
                MetricType::COUNTER,
                short_circuits,
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Registry;

    fn metric_with_labels<'a>(
        families: &'a [MetricFamily],
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<&'a Metric> {
        let family = families.iter().find(|family| family.get_name() == name)?;
        family.get_metric().iter().find(|metric| {
            labels.iter().all(|(expected_name, expected_value)| {
                metric.get_label().iter().any(|label| {
                    label.get_name() == *expected_name && label.get_value() == *expected_value
                })
            })
        })
    }

    #[test]
    fn label_slot_mapping_matches_low_cardinality_contract() {
        assert_eq!(method_slot_index("GET"), (0, "GET"));
        assert_eq!(method_slot_index("POST"), (1, "POST"));
        assert_eq!(method_slot_index("CONNECT"), (8, "CONNECT"));
        assert_eq!(method_slot_index("FOO"), (9, "other"));
        assert_eq!(METHOD_LABELS[9], "other");

        assert_eq!(status_slot_index(200), (2, "200"));
        assert_eq!(status_slot_index(404), (15, "404"));
        assert_eq!(status_slot_index(429), (27, "429"));
        assert_eq!(status_slot_index(502), (31, "502"));
        assert_eq!(
            status_slot_index(418),
            (37, "4xx"),
            "未列出状态码必须按区间聚合"
        );
        assert_eq!(status_slot_index(299), (35, "2xx"));
        assert_eq!(status_slot_index(999), (39, "other"));
        assert_eq!(status_slot_index(0), (39, "other"));
        for (idx, label) in STATUS_LABELS.iter().enumerate() {
            assert!(
                STATUS_LABELS[..idx]
                    .iter()
                    .all(|existing| existing != label),
                "状态标签槽位不得重复: {label}"
            );
        }
    }

    #[test]
    fn route_metrics_store_collects_four_families_and_evicts_removed_routes() {
        let registry = Registry::new();
        let store = RouteMetricsStore::new().expect("创建路由指标存储");
        registry
            .register(Box::new(store.clone()))
            .expect("注册路由指标存储");

        let route_a = store.try_entry("route-a").expect("未淘汰时应允许登记");
        route_a.record_request("GET", 200);
        route_a.record_request("GET", 200);
        route_a.record_request("POST", 418);
        route_a.observe_duration("GET", Duration::from_millis(12));
        route_a.record_short_circuit("RateLimit", 429);
        route_a.record_upstream_error("upstream_timeout");

        let route_b = store.try_entry("route-b").expect("未淘汰时应允许登记");
        route_b.record_request("GET", 404);
        let unmatched = store
            .try_entry("unmatched")
            .expect("unmatched 槽位应允许登记");
        unmatched.record_request("GET", 404);

        let families = registry.gather();
        let request_metric = metric_with_labels(
            &families,
            REQUESTS_NAME,
            &[("route", "route-a"), ("method", "GET"), ("status", "200")],
        )
        .expect("应输出 route-a GET 200 指标");
        assert_eq!(request_metric.get_counter().get_value(), 2.0);
        let bucket_metric = metric_with_labels(
            &families,
            REQUESTS_NAME,
            &[("route", "route-a"), ("method", "POST"), ("status", "4xx")],
        )
        .expect("未列出状态码应聚合到 4xx 桶");
        assert_eq!(bucket_metric.get_counter().get_value(), 1.0);
        let duration_metric = metric_with_labels(
            &families,
            DURATION_NAME,
            &[("route", "route-a"), ("method", "GET")],
        )
        .expect("应输出耗时直方图");
        assert_eq!(duration_metric.get_histogram().get_sample_count(), 1);
        assert!(duration_metric.get_histogram().get_sample_sum() > 0.0);
        let short_circuit_metric = metric_with_labels(
            &families,
            SHORT_CIRCUIT_NAME,
            &[
                ("route", "route-a"),
                ("plugin", "RateLimit"),
                ("status", "429"),
            ],
        )
        .expect("应输出短路指标");
        assert_eq!(short_circuit_metric.get_counter().get_value(), 1.0);
        let upstream_error_metric = metric_with_labels(
            &families,
            UPSTREAM_ERROR_NAME,
            &[("route", "route-a"), ("error_type", "upstream_timeout")],
        )
        .expect("应输出上游错误指标");
        assert_eq!(upstream_error_metric.get_counter().get_value(), 1.0);

        let active = HashSet::from([Arc::<str>::from("route-a")]);
        store.retain_route_ids(active);
        assert_eq!(store.route_entry_count(), 2, "应保留 route-a 与 unmatched");
        assert!(
            store.try_entry("route-b").is_none(),
            "已淘汰路由不得再被建档"
        );

        let families = registry.gather();
        assert!(
            metric_with_labels(&families, REQUESTS_NAME, &[("route", "route-b")]).is_none(),
            "被淘汰路由的指标不得继续出现在抓取结果中"
        );
        assert!(
            metric_with_labels(&families, REQUESTS_NAME, &[("route", "unmatched")]).is_some(),
            "unmatched 槽位必须始终保留"
        );
    }
}
