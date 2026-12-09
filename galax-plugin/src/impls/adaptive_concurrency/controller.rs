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
    /// 从请求头字符串解析优先级
    pub fn from_header_value(val: &str) -> Self {
        match val.to_ascii_lowercase().as_str() {
            "high" | "critical" | "p0" | "p1" => RequestPriority::High,
            "low" | "background" | "offline" | "p3" | "p4" => RequestPriority::Low,
            _ => RequestPriority::Medium,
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

/// 采样统计窗口（受轻量级 Mutex 保护，仅采样周期满时结算）
struct SampleWindow {
    total_rtt_nanos: u64,
    count: usize,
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
    /// 采样窗口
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
            config: ArcSwap::new(Arc::new(config)),
            sample_window: Mutex::new(SampleWindow {
                total_rtt_nanos: 0,
                count: 0,
                probe_start: None,
                last_probe_time: now,
            }),
        }
    }

    /// 原位热更新控制器参数（保留已采样的 `min_rtt_nanos` 与动态并发窗口）。
    pub fn reconfigure(&self, new_cfg: ControllerConfig) {
        let clamped = self
            .limit
            .load(Ordering::Relaxed)
            .clamp(new_cfg.min_concurrency, new_cfg.max_concurrency);
        self.limit.store(clamped, Ordering::Relaxed);
        self.config.store(Arc::new(new_cfg));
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

    /// 更新 CPU 使用率
    pub fn update_cpu_usage(&self, cpu_pct: f32) {
        let scaled = (cpu_pct.clamp(0.0, 100.0) * 100.0) as u32;
        self.cpu_usage_scaled.store(scaled, Ordering::Relaxed);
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

    /// 释放并发槽位并上报本次请求的 RTT 耗时
    pub fn release_and_record(&self, rtt: Duration) {
        let cfg = self.config.load();
        // 安全递减并发在途计数
        galax_common::atomic_saturating_dec(&self.current_concurrency, Ordering::Relaxed);

        let rtt_nanos = rtt.as_nanos().min(u64::MAX as u128) as u64;
        let now = Instant::now();

        // 更新采样窗口
        let mut window = self.sample_window.lock();
        window.total_rtt_nanos = window.total_rtt_nanos.saturating_add(rtt_nanos);
        window.count += 1;

        // 检查 min_rtt 探测周期
        let in_probe = if let Some(probe_start) = window.probe_start {
            if now.duration_since(probe_start) >= cfg.min_rtt_probe_duration {
                // 探测期结束
                window.probe_start = None;
                window.last_probe_time = now;
                false
            } else {
                true
            }
        } else if now.duration_since(window.last_probe_time) >= cfg.min_rtt_probe_interval {
            // 触发进入新的探测期
            window.probe_start = Some(now);
            // 探测开始时重置 min_rtt 为当前值
            self.min_rtt_nanos.store(rtt_nanos, Ordering::Relaxed);
            true
        } else {
            false
        };

        if in_probe {
            // 探测期内不断刷新记录最小 RTT
            let current_min = self.min_rtt_nanos.load(Ordering::Relaxed);
            if rtt_nanos < current_min {
                self.min_rtt_nanos.store(rtt_nanos, Ordering::Relaxed);
            }
        } else {
            // 正常期间记录更小的 min_rtt
            let current_min = self.min_rtt_nanos.load(Ordering::Relaxed);
            if rtt_nanos < current_min {
                self.min_rtt_nanos.store(rtt_nanos, Ordering::Relaxed);
            }
        }

        // 当采样请求数达到窗口大小时，执行梯度计算调整并发限额
        if window.count >= cfg.sample_window_requests {
            let sample_rtt_nanos = window.total_rtt_nanos / (window.count as u64);
            let min_rtt_nanos = self.min_rtt_nanos.load(Ordering::Relaxed).max(1);

            // 计算梯度 = minRTT / sampleRTT
            let gradient = (min_rtt_nanos as f64) / (sample_rtt_nanos.max(1) as f64);
            let current_limit = self.limit.load(Ordering::Relaxed) as f64;

            let new_limit = if gradient >= 1.0 {
                // 延迟极低或无排队：平滑扩容
                current_limit + cfg.headroom
            } else {
                // 排队加剧：按梯度比例快速缩容
                (current_limit * gradient).max(cfg.min_concurrency as f64)
            };

            let clamped_limit =
                (new_limit.round() as usize).clamp(cfg.min_concurrency, cfg.max_concurrency);

            self.limit.store(clamped_limit, Ordering::Relaxed);

            // 重置窗口
            window.total_rtt_nanos = 0;
            window.count = 0;
        }
    }
}
