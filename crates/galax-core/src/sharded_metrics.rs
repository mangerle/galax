//! 缓存行对齐分片 Prometheus 原子指标原语。
//!
//! # 设计原理（Why）
//! 在 8 核及以上高并发网关数据面（170k+ QPS）中，每请求均需写入全局 `galax_active_requests`
//! （`inc` + `dec` 两次 RMW）与 `galax_upstream_connections_total`（`inc` 一次 RMW）。
//! 标准 `prometheus::IntGauge` / `IntCounter` 底层为单个共享原子变量，所有工作线程高频争用
//! 同一条 CPU 缓存行，触发严重的 MESI 缓存行乒乓效应（Cache-Line Bouncing）。
//!
//! 本模块采用「128 字节缓存行填充 + 线程固定分片槽位 + 抓取期聚合」架构：
//! - 每个分片以 `#[repr(align(128))]` 独立对齐，规避 x86-64/ARM64 邻近缓存行空间预取器伪共享；
//! - 工作线程通过 `thread_local!` 绑定固定分片索引（模 64），热路径写入退化为线程私有 L1 缓存
//!   命中的 `Relaxed` 原子操作，彻底消除跨核缓存行失效；
//! - 仅在 `/metrics` 低频抓取执行 [`Collector::collect`] 时顺序汇总 64 个分片，对外输出的
//!   Prometheus `MetricFamily` 名称、类型、标签与语义与标准指标完全等价。
//!
//! # 代价与局限（Trade-offs）
//! - 每个分片指标常驻内存约 `64 × 128B = 8 KiB`，仅适用于极少数全局超高频指标；
//! - `Gauge::get()` 聚合读取的是无全局锁的瞬时近似快照（与 Prometheus 抓取语义一致）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use dashmap::DashMap;
use prometheus::core::{Collector, Desc};
use prometheus::proto::{
    Bucket, Counter, Gauge, Histogram, LabelPair, Metric, MetricFamily, MetricType,
};

/// 分片槽位总数（2 的幂，位掩码取模零除法开销）。
const SHARD_COUNT: usize = 64;
const SHARD_MASK: usize = SHARD_COUNT - 1;

/// 全局递增线程分片分配器，使各工作线程均匀分散至不同缓存行。
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// 当前线程固定的分片索引，首次访问时一次性分配。
    static THREAD_SHARD_IDX: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & SHARD_MASK;
}

#[inline]
fn current_shard_idx() -> usize {
    THREAD_SHARD_IDX.with(|idx| *idx)
}

/// 128 字节缓存行对齐的有符号原子槽位（用于分片 Gauge）。
#[repr(align(128))]
struct PaddedAtomicI64(AtomicI64);

impl PaddedAtomicI64 {
    const fn new(v: i64) -> Self {
        Self(AtomicI64::new(v))
    }
}

/// 128 字节缓存行对齐的无符号原子槽位（用于分片 Counter）。
#[repr(align(128))]
struct PaddedAtomicU64(AtomicU64);

impl PaddedAtomicU64 {
    const fn new(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }
}

/// 分片无锁整数计数器（支持多核零伪共享 `inc` 与抓取期聚合）。
pub(crate) struct ShardedIntCounter {
    shards: Box<[PaddedAtomicU64; SHARD_COUNT]>,
}

impl ShardedIntCounter {
    pub(crate) fn new() -> Self {
        let shards = std::array::from_fn(|_| PaddedAtomicU64::new(0));
        Self {
            shards: Box::new(shards),
        }
    }

    /// 递增当前线程专属分片计数（`Relaxed` 内存序，单条缓存行无跨核争用）。
    #[inline]
    pub(crate) fn inc(&self) {
        self.shards[current_shard_idx()]
            .0
            .fetch_add(1, Ordering::Relaxed);
    }

    /// 汇总全部分片得到当前总计数值。
    pub(crate) fn get(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.0.load(Ordering::Relaxed))
            .fold(0u64, u64::saturating_add)
    }
}

/// 分片无锁整数 Gauge，实现 [`Collector`] 可直接注册进 `prometheus::Registry`。
#[derive(Clone)]
pub(crate) struct ShardedIntGauge {
    name: &'static str,
    help: &'static str,
    desc: Desc,
    shards: Arc<[PaddedAtomicI64; SHARD_COUNT]>,
}

impl ShardedIntGauge {
    /// 创建分片 Gauge 并构造对应 Prometheus 描述符。
    ///
    /// # Errors
    /// 指标名称或帮助文本不符合 Prometheus 规范时返回错误。
    pub(crate) fn new(name: &'static str, help: &'static str) -> prometheus::Result<Self> {
        let desc = Desc::new(
            name.to_string(),
            help.to_string(),
            Vec::new(),
            std::collections::HashMap::new(),
        )?;
        let shards: Box<[PaddedAtomicI64; SHARD_COUNT]> =
            Box::new(std::array::from_fn(|_| PaddedAtomicI64::new(0)));
        Ok(Self {
            name,
            help,
            desc,
            shards: Arc::from(shards),
        })
    }

    /// 在当前线程专属分片上 +1。
    #[inline]
    pub(crate) fn inc(&self) {
        self.shards[current_shard_idx()]
            .0
            .fetch_add(1, Ordering::Relaxed);
    }

    /// 在当前线程专属分片上 -1（允许跨线程配对 `inc`/`dec`，聚合求和结果精确守恒）。
    #[inline]
    pub(crate) fn dec(&self) {
        self.shards[current_shard_idx()]
            .0
            .fetch_sub(1, Ordering::Relaxed);
    }

    /// 汇总全部分片得到当前 Gauge 瞬时值。
    pub(crate) fn get(&self) -> i64 {
        self.shards
            .iter()
            .map(|s| s.0.load(Ordering::Relaxed))
            .fold(0i64, i64::saturating_add)
    }
}

impl Collector for ShardedIntGauge {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.desc]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut gauge = Gauge::default();
        gauge.set_value(self.get() as f64);

        let mut metric = Metric::default();
        metric.set_gauge(gauge);

        let mut mf = MetricFamily::default();
        mf.set_name(self.name.to_string());
        mf.set_help(self.help.to_string());
        mf.set_field_type(MetricType::GAUGE);
        mf.set_metric(vec![metric].into());
        vec![mf]
    }
}

/// 二元布尔标签分片计数器向量（专用于 `reused="true"|"false"` 等固定双标签高频计数）。
#[derive(Clone)]
pub(crate) struct ShardedBoolCounterVec {
    name: &'static str,
    help: &'static str,
    label_name: &'static str,
    desc: Desc,
    true_counter: Arc<ShardedIntCounter>,
    false_counter: Arc<ShardedIntCounter>,
}

impl ShardedBoolCounterVec {
    /// 创建二元布尔标签分片计数器向量。
    ///
    /// # Errors
    /// 指标名称、帮助文本或标签名非法时返回错误。
    pub(crate) fn new(
        name: &'static str,
        help: &'static str,
        label_name: &'static str,
    ) -> prometheus::Result<Self> {
        let desc = Desc::new(
            name.to_string(),
            help.to_string(),
            vec![label_name.to_string()],
            std::collections::HashMap::new(),
        )?;
        Ok(Self {
            name,
            help,
            label_name,
            desc,
            true_counter: Arc::new(ShardedIntCounter::new()),
            false_counter: Arc::new(ShardedIntCounter::new()),
        })
    }

    /// 返回指定布尔标签对应的分片计数器引用（零哈希、零锁）。
    #[inline]
    pub(crate) fn counter(&self, flag: bool) -> &ShardedIntCounter {
        if flag {
            &self.true_counter
        } else {
            &self.false_counter
        }
    }

    fn build_metric(&self, label_val: &str, value: u64) -> Metric {
        let mut lp = LabelPair::default();
        lp.set_name(self.label_name.to_string());
        lp.set_value(label_val.to_string());

        let mut counter = Counter::default();
        counter.set_value(value as f64);

        let mut metric = Metric::default();
        metric.set_label(vec![lp].into());
        metric.set_counter(counter);
        metric
    }
}

impl Collector for ShardedBoolCounterVec {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.desc]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut mf = MetricFamily::default();
        mf.set_name(self.name.to_string());
        mf.set_help(self.help.to_string());
        mf.set_field_type(MetricType::COUNTER);
        mf.set_metric(
            vec![
                self.build_metric("true", self.true_counter.get()),
                self.build_metric("false", self.false_counter.get()),
            ]
            .into(),
        );
        vec![mf]
    }
}

/// 分片无标签计数器，实现 [`Collector`] 可直接注册进 `prometheus::Registry`。
#[derive(Clone)]
pub(crate) struct ShardedCounter {
    name: String,
    help: String,
    desc: Desc,
    inner: Arc<ShardedIntCounter>,
}

impl ShardedCounter {
    /// 创建分片计数器并构造对应 Prometheus 描述符。
    ///
    /// # Errors
    /// 指标名称或帮助文本不符合 Prometheus 规范时返回错误。
    pub(crate) fn new(name: &str, help: &str) -> prometheus::Result<Self> {
        let desc = Desc::new(
            name.to_string(),
            help.to_string(),
            Vec::new(),
            HashMap::new(),
        )?;
        Ok(Self {
            name: name.to_string(),
            help: help.to_string(),
            desc,
            inner: Arc::new(ShardedIntCounter::new()),
        })
    }

    /// 在当前线程专属分片 +1。
    #[inline]
    pub(crate) fn inc(&self) {
        self.inner.inc();
    }

    /// 汇总全部分片得到当前总计数值（供测试核验）。
    #[cfg(test)]
    #[inline]
    pub(crate) fn get(&self) -> u64 {
        self.inner.get()
    }
}

impl Collector for ShardedCounter {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.desc]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut counter = Counter::default();
        counter.set_value(self.inner.get() as f64);
        let mut metric = Metric::default();
        metric.set_counter(counter);
        let mut mf = MetricFamily::default();
        mf.set_name(self.name.clone());
        mf.set_help(self.help.clone());
        mf.set_field_type(MetricType::COUNTER);
        mf.set_metric(vec![metric].into());
        vec![mf]
    }
}

/// 分片标签计数器公共内部状态。
struct ShardedLabeledCounterInner {
    name: String,
    help: String,
    label_names: Vec<String>,
    desc: Desc,
    entries: DashMap<Vec<String>, Arc<ShardedIntCounter>>,
}

/// 标签组合惰性登记的分片计数器向量（抓取期聚合）。
///
/// 每个热点标签组合对应一个 64 分片无锁计数器；路由指标缓存直接持有返回的
/// `Arc<ShardedIntCounter>`，请求热路径仅做线程本地缓存行写入，无锁、无哈希。
#[derive(Clone)]
pub(crate) struct ShardedLabeledCounterVec {
    inner: Arc<ShardedLabeledCounterInner>,
}

impl ShardedLabeledCounterVec {
    /// 创建分片标签计数器向量。
    ///
    /// # Errors
    /// 指标名、帮助文本或标签名不合规时返回错误。
    pub(crate) fn new(name: &str, help: &str, label_names: &[&str]) -> prometheus::Result<Self> {
        let labels: Vec<String> = label_names.iter().map(|name| (*name).to_string()).collect();
        let desc = Desc::new(
            name.to_string(),
            help.to_string(),
            labels.clone(),
            HashMap::new(),
        )?;
        Ok(Self {
            inner: Arc::new(ShardedLabeledCounterInner {
                name: name.to_string(),
                help: help.to_string(),
                label_names: labels,
                desc,
                entries: DashMap::new(),
            }),
        })
    }

    fn label_key(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_string()).collect()
    }

    /// 返回指定标签组合的分片计数器句柄，不存在时原子创建一次。
    pub(crate) fn counter_for(&self, labels: &[&str]) -> Arc<ShardedIntCounter> {
        let key = Self::label_key(labels);
        if let Some(existing) = self.inner.entries.get(&key) {
            return Arc::clone(existing.value());
        }
        let entry = self
            .inner
            .entries
            .entry(key)
            .or_insert_with(|| Arc::new(ShardedIntCounter::new()));
        Arc::clone(entry.value())
    }

    /// 查询指定标签组合当前累计值（不存在返回 0，供测试与诊断使用）。
    #[cfg(test)]
    pub(crate) fn get_value(&self, labels: &[&str]) -> u64 {
        let key = Self::label_key(labels);
        self.inner
            .entries
            .get(&key)
            .map_or(0, |entry| entry.value().get())
    }
}

impl Collector for ShardedLabeledCounterVec {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.inner.desc]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut metrics = Vec::with_capacity(self.inner.entries.len());
        for entry in self.inner.entries.iter() {
            let mut metric = Metric::default();
            let mut label_pairs = Vec::with_capacity(entry.key().len());
            for (name, value) in self.inner.label_names.iter().zip(entry.key().iter()) {
                let mut lp = LabelPair::default();
                lp.set_name(name.clone());
                lp.set_value(value.clone());
                label_pairs.push(lp);
            }
            metric.set_label(label_pairs.into());
            let mut counter = Counter::default();
            counter.set_value(entry.value().get() as f64);
            metric.set_counter(counter);
            metrics.push(metric);
        }
        let mut mf = MetricFamily::default();
        mf.set_name(self.inner.name.clone());
        mf.set_help(self.inner.help.clone());
        mf.set_field_type(MetricType::COUNTER);
        mf.set_metric(metrics.into());
        vec![mf]
    }
}

/// 分片直方图桶边界（秒），与历史 `galax_request_duration_seconds` 配置保持一致。
const REQUEST_DURATION_BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const REQUEST_DURATION_BUCKET_COUNT: usize = REQUEST_DURATION_BOUNDS.len();
const HISTOGRAM_SHARD_COUNT: usize = 16;

#[repr(align(128))]
struct HistogramShard {
    buckets: [AtomicU64; REQUEST_DURATION_BUCKET_COUNT],
    count: AtomicU64,
    sum_bits: AtomicU64,
}

impl HistogramShard {
    fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_bits: AtomicU64::new(0),
        }
    }

    #[inline]
    fn observe(&self, value: f64, bucket_idx: Option<usize>) {
        if let Some(idx) = bucket_idx {
            self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut current_bits = self.sum_bits.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(current_bits) + value).to_bits();
            match self.sum_bits.compare_exchange_weak(
                current_bits,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current_bits = actual,
            }
        }
    }
}

/// 分片直方图聚合视图。
pub(crate) struct HistogramSnapshot {
    pub(crate) count: u64,
    pub(crate) sum: f64,
    pub(crate) buckets: [u64; REQUEST_DURATION_BUCKET_COUNT],
}

/// 16 分片缓存行对齐直方图：热路径按线程分片原子累加，抓取时汇总为 Prometheus 直方图。
pub(crate) struct ShardedHistogram {
    shards: Box<[HistogramShard; HISTOGRAM_SHARD_COUNT]>,
}

impl ShardedHistogram {
    pub(crate) fn new() -> Self {
        Self {
            shards: Box::new(std::array::from_fn(|_| HistogramShard::new())),
        }
    }

    /// 记录一次观测值；按线程映射分片写入对应桶、计数与总和。
    #[inline]
    pub(crate) fn observe(&self, value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        let bucket_idx = REQUEST_DURATION_BOUNDS
            .iter()
            .position(|bound| value <= *bound);
        let shard = current_shard_idx() % HISTOGRAM_SHARD_COUNT;
        self.shards[shard].observe(value, bucket_idx);
    }

    /// 汇总全部分片得到直方图快照。
    pub(crate) fn snapshot(&self) -> HistogramSnapshot {
        let mut count = 0u64;
        let mut sum = 0.0f64;
        let mut buckets = [0u64; REQUEST_DURATION_BUCKET_COUNT];
        for shard in &self.shards {
            count = count.saturating_add(shard.count.load(Ordering::Relaxed));
            sum += f64::from_bits(shard.sum_bits.load(Ordering::Relaxed));
            for (idx, bucket) in shard.buckets.iter().enumerate() {
                buckets[idx] = buckets[idx].saturating_add(bucket.load(Ordering::Relaxed));
            }
        }
        HistogramSnapshot {
            count,
            sum,
            buckets,
        }
    }
}

impl HistogramSnapshot {
    fn to_proto(&self) -> Histogram {
        let mut cumulative = 0u64;
        let mut proto_buckets = Vec::with_capacity(REQUEST_DURATION_BUCKET_COUNT);
        for (idx, bound) in REQUEST_DURATION_BOUNDS.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.buckets[idx]);
            let mut bucket = Bucket::default();
            bucket.set_cumulative_count(cumulative);
            bucket.set_upper_bound(*bound);
            proto_buckets.push(bucket);
        }
        let mut histogram = Histogram::default();
        histogram.set_sample_count(self.count);
        histogram.set_sample_sum(self.sum);
        histogram.set_bucket(proto_buckets.into());
        histogram
    }
}

struct ShardedLabeledHistogramInner {
    name: String,
    help: String,
    label_names: Vec<String>,
    desc: Desc,
    entries: DashMap<Vec<String>, Arc<ShardedHistogram>>,
}

/// 标签组合惰性登记的分片直方图向量（抓取期聚合）。
#[derive(Clone)]
pub(crate) struct ShardedLabeledHistogramVec {
    inner: Arc<ShardedLabeledHistogramInner>,
}

impl ShardedLabeledHistogramVec {
    /// 创建分片标签直方图向量。
    ///
    /// # Errors
    /// 指标名、帮助文本或标签名不合规时返回错误。
    pub(crate) fn new(name: &str, help: &str, label_names: &[&str]) -> prometheus::Result<Self> {
        let labels: Vec<String> = label_names.iter().map(|name| (*name).to_string()).collect();
        let desc = Desc::new(
            name.to_string(),
            help.to_string(),
            labels.clone(),
            HashMap::new(),
        )?;
        Ok(Self {
            inner: Arc::new(ShardedLabeledHistogramInner {
                name: name.to_string(),
                help: help.to_string(),
                label_names: labels,
                desc,
                entries: DashMap::new(),
            }),
        })
    }

    fn label_key(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_string()).collect()
    }

    /// 返回指定标签组合的分片直方图句柄，不存在时原子创建一次。
    pub(crate) fn histogram_for(&self, labels: &[&str]) -> Arc<ShardedHistogram> {
        let key = Self::label_key(labels);
        if let Some(existing) = self.inner.entries.get(&key) {
            return Arc::clone(existing.value());
        }
        let entry = self
            .inner
            .entries
            .entry(key)
            .or_insert_with(|| Arc::new(ShardedHistogram::new()));
        Arc::clone(entry.value())
    }

    /// 记录一次观测（动态标签组合的测试便捷入口）。
    #[cfg(test)]
    pub(crate) fn observe(&self, labels: &[&str], value: f64) {
        self.histogram_for(labels).observe(value);
    }

    /// 查询指定标签组合的样本计数（不存在返回 0，供测试与诊断使用）。
    #[cfg(test)]
    pub(crate) fn sample_count(&self, labels: &[&str]) -> u64 {
        let key = Self::label_key(labels);
        self.inner
            .entries
            .get(&key)
            .map_or(0, |entry| entry.value().snapshot().count)
    }
}

impl Collector for ShardedLabeledHistogramVec {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.inner.desc]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut metrics = Vec::with_capacity(self.inner.entries.len());
        for entry in self.inner.entries.iter() {
            let mut metric = Metric::default();
            let mut label_pairs = Vec::with_capacity(entry.key().len());
            for (name, value) in self.inner.label_names.iter().zip(entry.key().iter()) {
                let mut lp = LabelPair::default();
                lp.set_name(name.clone());
                lp.set_value(value.clone());
                label_pairs.push(lp);
            }
            metric.set_label(label_pairs.into());
            metric.set_histogram(entry.value().snapshot().to_proto());
            metrics.push(metric);
        }
        let mut mf = MetricFamily::default();
        mf.set_name(self.inner.name.clone());
        mf.set_help(self.inner.help.clone());
        mf.set_field_type(MetricType::HISTOGRAM);
        mf.set_metric(metrics.into());
        vec![mf]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Registry;

    #[test]
    fn sharded_gauge_cross_thread_inc_dec_conserves_total_and_collects() {
        let registry = Registry::new();
        let gauge = ShardedIntGauge::new("test_active_requests", "测试活跃请求").unwrap();
        registry.register(Box::new(gauge.clone())).unwrap();

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let g = gauge.clone();
                std::thread::spawn(move || {
                    for _ in 0..1_000 {
                        g.inc();
                    }
                    for _ in 0..400 {
                        g.dec();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(gauge.get(), 2_400);
        let families = registry.gather();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].get_name(), "test_active_requests");
        assert_eq!(families[0].get_metric()[0].get_gauge().get_value(), 2400.0);
    }

    #[test]
    fn sharded_labeled_counter_and_histogram_collect() {
        let registry = Registry::new();
        let counter = ShardedLabeledCounterVec::new(
            "test_labeled_requests",
            "测试标签请求",
            &["route", "status"],
        )
        .unwrap();
        let histogram = ShardedLabeledHistogramVec::new(
            "test_labeled_duration",
            "测试标签耗时",
            &["route", "method"],
        )
        .unwrap();
        let total = ShardedCounter::new("test_route_failures", "测试路由失败").unwrap();
        registry.register(Box::new(counter.clone())).unwrap();
        registry.register(Box::new(histogram.clone())).unwrap();
        registry.register(Box::new(total.clone())).unwrap();

        counter.counter_for(&["route-a", "200"]).inc();
        counter.counter_for(&["route-a", "200"]).inc();
        histogram.observe(&["route-a", "GET"], 0.012);
        total.inc();

        assert_eq!(counter.get_value(&["route-a", "200"]), 2);
        assert_eq!(histogram.sample_count(&["route-a", "GET"]), 1);
        assert_eq!(total.get(), 1);
        let families = registry.gather();
        let counter_family = families
            .iter()
            .find(|family| family.get_name() == "test_labeled_requests")
            .expect("应包含标签计数器指标族");
        assert_eq!(counter_family.get_metric().len(), 1);
        assert_eq!(
            counter_family.get_metric()[0].get_counter().get_value(),
            2.0
        );
        let histogram_family = families
            .iter()
            .find(|family| family.get_name() == "test_labeled_duration")
            .expect("应包含标签直方图指标族");
        let proto_histogram = histogram_family.get_metric()[0].get_histogram();
        assert_eq!(proto_histogram.get_sample_count(), 1);
        assert!(proto_histogram.get_sample_sum() > 0.0);
        assert!(!proto_histogram.get_bucket().is_empty());
    }

    #[test]
    fn sharded_bool_counter_vec_collects_both_labels() {
        let registry = Registry::new();
        let vec =
            ShardedBoolCounterVec::new("test_upstream_connections_total", "测试上游连接", "reused")
                .unwrap();
        registry.register(Box::new(vec.clone())).unwrap();

        vec.counter(true).inc();
        vec.counter(true).inc();
        vec.counter(false).inc();

        assert_eq!(vec.counter(true).get(), 2);
        assert_eq!(vec.counter(false).get(), 1);

        let families = registry.gather();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].get_name(), "test_upstream_connections_total");
        assert_eq!(families[0].get_metric().len(), 2);
    }
}
