use arc_swap::ArcSwap;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 请求优先级枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RequestPriority {
    /// 低优先级（离线任务、爬虫、推荐流等）
    Low = 0,
    /// 普通优先级（默认业务请求）
    Medium = 1,
    /// 高优先级（核心交易、下单、鉴权等）
    High = 2,
}

impl RequestPriority {
    /// 从请求头字符串解析优先级（零堆分配 ASCII 忽略大小写匹配）
    pub fn from_header_value(val: &str) -> Self {
        if val.eq_ignore_ascii_case("high")
            || val.eq_ignore_ascii_case("critical")
            || val.eq_ignore_ascii_case("p0")
            || val.eq_ignore_ascii_case("p1")
        {
            RequestPriority::High
        } else if val.eq_ignore_ascii_case("low")
            || val.eq_ignore_ascii_case("background")
            || val.eq_ignore_ascii_case("offline")
            || val.eq_ignore_ascii_case("p3")
            || val.eq_ignore_ascii_case("p4")
        {
            RequestPriority::Low
        } else {
            RequestPriority::Medium
        }
    }
}

/// 自适应梯度控制器的内部配置
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    pub min_concurrency: usize,
    pub max_concurrency: usize,
    pub initial_concurrency: usize,
    pub sample_window_requests: usize,
    pub min_rtt_probe_interval: Duration,
    pub min_rtt_probe_duration: Duration,
    pub headroom: f64,
    pub cpu_threshold: Option<f32>,
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            min_concurrency: 5,
            max_concurrency: 1000,
            initial_concurrency: 20,
            sample_window_requests: 100,
            min_rtt_probe_interval: Duration::from_secs(300),
            min_rtt_probe_duration: Duration::from_secs(2),
            headroom: 1.0,
            cpu_threshold: Some(85.0),
        }
    }
}

/// 探测与窗口结算控制状态（仅每 `sample_window_requests` 次请求结算一次，低频持锁）
struct SampleWindow {
    probe_start: Option<Instant>,
    last_probe_time: Instant,
}

/// 自适应并发控制器：基于 BBR 延迟梯度与 CPU 水位动态伸缩并发窗口
pub struct AdaptiveController {
    config: ArcSwap<ControllerConfig>,
    /// 当前在途请求数
    current_concurrency: AtomicUsize,
    /// 当前动态计算出的并发上限
    limit: AtomicUsize,
    /// 当前观测到的无拥塞最小 RTT（纳秒）
    min_rtt_nanos: AtomicU64,
    /// 系统 CPU 使用率（定点数表示：8550 表示 85.50%）
    cpu_usage_scaled: AtomicU32,
    /// 无锁累计采样 RTT（纳秒）与请求计数，仅达窗口阈值时进 `sample_window` 结算
    pending_rtt_nanos: AtomicU64,
    pending_count: AtomicUsize,
    /// 采样窗口探测与结算锁（将每请求全局锁降频 100x）
    sample_window: Mutex<SampleWindow>,
}

impl AdaptiveController {
    pub fn new(config: ControllerConfig) -> Self {
        let initial_limit = config
            .initial_concurrency
            .clamp(config.min_concurrency, config.max_concurrency);
        let now = Instant::now();

        Self {
            current_concurrency: AtomicUsize::new(0),
            limit: AtomicUsize::new(initial_limit),
            // 初始最小 RTT 设为 10ms (10,000,000ns)
            min_rtt_nanos: AtomicU64::new(10_000_000),
            cpu_usage_scaled: AtomicU32::new(0),
            pending_rtt_nanos: AtomicU64::new(0),
            pending_count: AtomicUsize::new(0),
            config: ArcSwap::new(Arc::new(config)),
            sample_window: Mutex::new(SampleWindow {
                probe_start: None,
                last_probe_time: now,
            }),
        }
    }

    /// 获取当前在途并发数
    pub fn current_concurrency(&self) -> usize {
        self.current_concurrency.load(Ordering::Relaxed)
    }

    /// 获取当前动态并发上限
    pub fn current_limit(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    /// 获取当前观测到的 min_rtt
    pub fn min_rtt(&self) -> Duration {
        Duration::from_nanos(self.min_rtt_nanos.load(Ordering::Relaxed))
    }

    /// 获取当前采集到的 CPU 使用率（百分比 0.0 ~ 100.0）
    pub fn cpu_usage(&self) -> f32 {
        (self.cpu_usage_scaled.load(Ordering::Relaxed) as f32) / 100.0
    }

    /// 更新 CPU 使用率（仅在数值实际变化时写入，避免 200k QPS 跨核原子写乒乓）
    pub fn update_cpu_usage(&self, cpu_pct: f32) {
        let scaled = (cpu_pct.clamp(0.0, 100.0) * 100.0) as u32;
        if self.cpu_usage_scaled.load(Ordering::Relaxed) != scaled {
            self.cpu_usage_scaled.store(scaled, Ordering::Relaxed);
        }
    }

    /// 尝试申请并发槽位
    ///
    /// 返回 Ok(()) 表示通过；Err(reason) 表示因过载或并发超限被拒绝
    pub fn try_acquire(&self, priority: RequestPriority) -> Result<(), &'static str> {
        let cfg = self.config.load();
        let current_cpu = self.cpu_usage();

        // 1. 硬件 CPU 过载检查
        if let Some(threshold) = cfg.cpu_threshold {
            if current_cpu >= threshold + 10.0 {
                // 严重过载：仅允许 High 优先级核心流量
                if priority < RequestPriority::High {
                    return Err("系统 CPU 严重过载，丢弃非核心请求");
                }
            } else if current_cpu >= threshold {
                // 一般过载：丢弃 Low 优先级次要流量
                if priority == RequestPriority::Low {
                    return Err("系统 CPU 处于高负载水位，丢弃低优先级请求");
                }
            }
        }

        // 2. 自适应并发配额检查与 CAS 占用
        let max_allowed = self.limit.load(Ordering::Relaxed);

        // 高优先级允许借用 20% 的应急并发余量
        let effective_limit = match priority {
            RequestPriority::High => ((max_allowed as f64) * 1.2).ceil() as usize,
            RequestPriority::Medium => max_allowed,
            RequestPriority::Low => ((max_allowed as f64) * 0.8).floor() as usize,
        }
        .clamp(cfg.min_concurrency, cfg.max_concurrency);

        loop {
            let curr = self.current_concurrency.load(Ordering::Relaxed);
            if curr >= effective_limit {
                return Err("自适应动态并发限制达到上限");
            }

            if self
                .current_concurrency
                .compare_exchange_weak(curr, curr + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    /// 释放并发槽位并上报本次请求的 RTT 耗时。
    ///
    /// 常规请求仅执行无锁原子累加与最小 RTT 快路径比较；仅当采样数达到
    /// `sample_window_requests` 时才加锁结算梯度与探测周期，消除每请求全局 Mutex 串行化。
    pub fn release_and_record(&self, rtt: Duration) {
        let cfg = self.config.load();
        galax_model::atomic_saturating_dec(&self.current_concurrency, Ordering::Relaxed);

        let rtt_nanos = rtt.as_nanos().min(u64::MAX as u128) as u64;
        if rtt_nanos < self.min_rtt_nanos.load(Ordering::Relaxed) {
            self.min_rtt_nanos.fetch_min(rtt_nanos, Ordering::Relaxed);
        }

        self.pending_rtt_nanos
            .fetch_add(rtt_nanos, Ordering::Relaxed);
        let new_count = self.pending_count.fetch_add(1, Ordering::Relaxed) + 1;
        if new_count < cfg.sample_window_requests {
            return;
        }

        let now = Instant::now();
        let mut window = self.sample_window.lock();
        let count = self.pending_count.swap(0, Ordering::AcqRel);
        if count == 0 {
            return;
        }
        let total_rtt_nanos = self.pending_rtt_nanos.swap(0, Ordering::AcqRel);

        // 检查 min_rtt 探测周期
        if let Some(probe_start) = window.probe_start {
            if now.duration_since(probe_start) >= cfg.min_rtt_probe_duration {
                window.probe_start = None;
                window.last_probe_time = now;
            }
        } else if now.duration_since(window.last_probe_time) >= cfg.min_rtt_probe_interval {
            window.probe_start = Some(now);
            self.min_rtt_nanos.store(rtt_nanos, Ordering::Relaxed);
        }

        let sample_rtt_nanos = total_rtt_nanos / (count as u64);
        let min_rtt_nanos = self.min_rtt_nanos.load(Ordering::Relaxed).max(1);

        // 计算梯度 = minRTT / sampleRTT
        let gradient = (min_rtt_nanos as f64) / (sample_rtt_nanos.max(1) as f64);
        let current_limit = self.limit.load(Ordering::Relaxed) as f64;

        let new_limit = if gradient >= 1.0 {
            current_limit + cfg.headroom
        } else {
            (current_limit * gradient).max(cfg.min_concurrency as f64)
        };

        let clamped_limit =
            (new_limit.round() as usize).clamp(cfg.min_concurrency, cfg.max_concurrency);
        self.limit.store(clamped_limit, Ordering::Relaxed);
    }
}
