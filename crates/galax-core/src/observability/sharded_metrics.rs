//! 缓存行对齐分片 Prometheus 原子指标原语。
//!
//! # 设计原理（Why）
//! 在 8 核及以上高并发网关数据面中，每请求均需写入全局 `galax_active_requests`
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
//! - 每个分片指标常驻内存约 `64 × 128B = 8 KiB`，**仅允许用于极少数全局单点超高频指标**；
//! - 严禁将该原语录复用到按路由/标签展开的高基数维度：那会使每条路由常驻内存放大到
//!   百 MiB 级并随路由增删永久泄漏，路由级指标统一走 `route_metrics` 轻量可淘汰存储；
//! - `Gauge::get()` 聚合读取的是无全局锁的瞬时近似快照（与 Prometheus 抓取语义一致）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use prometheus::core::{Collector, Desc};
use prometheus::proto::{Counter, Gauge, LabelPair, Metric, MetricFamily, MetricType};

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
            HashMap::new(),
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

/// 二元布尔标签分片计数器向量（专用于 `reused="true"|"false"` 等固定双标签全局高频计数）。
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
            HashMap::new(),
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
    fn sharded_bool_counter_vec_and_plain_counter_collect() {
        let registry = Registry::new();
        let vec =
            ShardedBoolCounterVec::new("test_upstream_connections_total", "测试上游连接", "reused")
                .unwrap();
        let total = ShardedCounter::new("test_route_failures", "测试路由失败").unwrap();
        registry.register(Box::new(vec.clone())).unwrap();
        registry.register(Box::new(total.clone())).unwrap();

        vec.counter(true).inc();
        vec.counter(true).inc();
        vec.counter(false).inc();
        total.inc();

        assert_eq!(vec.counter(true).get(), 2);
        assert_eq!(vec.counter(false).get(), 1);
        assert_eq!(total.get(), 1);

        let families = registry.gather();
        let bool_family = families
            .iter()
            .find(|family| family.get_name() == "test_upstream_connections_total")
            .expect("应包含布尔标签计数器指标族");
        assert_eq!(bool_family.get_metric().len(), 2);
        let total_family = families
            .iter()
            .find(|family| family.get_name() == "test_route_failures")
            .expect("应包含无标签计数器指标族");
        assert_eq!(total_family.get_metric()[0].get_counter().get_value(), 1.0);
    }
}
