use crate::impls::circuit_breaker::recovery::RecoveryManager;
use crate::impls::circuit_breaker::statistics::{BreakerThresholds, SlidingWindow};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

/// 请求热路径无锁读取的熔断状态视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerView {
    pub state: BreakerState,
    pub open_until: Option<Instant>,
    pub probe_in_flight: bool,
    pub probe_started_at: Option<Instant>,
    pub probe_timeout: Duration,
    /// Closed 态下滑动窗口已满且失败/慢调用均为 0，正常快成功响应可直接免锁跳过。
    pub window_clean: bool,
    /// Closed 态下当前窗口内是否包含错误或慢调用（决定快成功路径是否需要异步推进滑窗）。
    pub window_has_errors: bool,
    /// 滑动窗口最大容量（供热路径原子快成功计数阈值对齐）。
    pub sliding_window_size: usize,
    /// 慢调用判定阈值（毫秒），供 `response_filter` 无锁快路径直接比较。
    pub slow_call_duration_ms: u64,
}

impl BreakerView {
    /// 当前请求是否可在不进入状态机锁的情况下判定。
    pub fn fast_decision(&self, now: Instant) -> Option<bool> {
        match self.state {
            BreakerState::Closed => Some(true),
            BreakerState::Open if self.open_until.is_some_and(|until| now < until) => Some(false),
            BreakerState::HalfOpen if self.probe_in_flight => self
                .probe_started_at
                .and_then(|started| started.checked_add(self.probe_timeout))
                .is_some_and(|deadline| now < deadline)
                .then_some(false),
            _ => None,
        }
    }
}

pub struct BreakerRuntime {
    pub(crate) state: BreakerState,
    pub(crate) window: SlidingWindow,
    pub(crate) recovery: RecoveryManager,
    pub(crate) slow_call_duration_ms: u64,
    /// HalfOpen 状态恢复到 Closed 所需的连续探测成功次数(可配置,默认 3)。
    half_open_success_threshold: usize,
}

/// 熔断器运行时构造参数对象，收敛多参数并保持清晰的字段语义。
pub struct BreakerRuntimeConfig {
    pub thresholds: BreakerThresholds,
    pub wait_duration: Duration,
    pub slow_call_duration_ms: u64,
    pub probe_timeout: Duration,
    pub half_open_success_threshold: usize,
}

impl BreakerRuntime {
    pub fn new(config: BreakerRuntimeConfig) -> Self {
        Self {
            state: BreakerState::Closed,
            window: SlidingWindow::new(config.thresholds),
            recovery: RecoveryManager::new(config.wait_duration, config.probe_timeout),
            slow_call_duration_ms: config.slow_call_duration_ms,
            half_open_success_threshold: config.half_open_success_threshold,
        }
    }

    /// 放弃在途探测:释放探测槽但不记录结果,保持 HalfOpen。
    ///
    /// 适用场景:探测请求被后续插件短路(如限流拒绝/鉴权 401),既未到达上游
    /// 也未产生响应——`response_filter`/`on_proxy_error` 都不会被调用,探测槽
    /// 只能靠 `check_probe_timeout`(默认 5s)超时释放,期间整条路由拒绝全部
    /// 流量(见 on_request 的 HalfOpen 分支)。短路的探测请求不反映上游健康度,
    /// 释放槽位让下一个请求成为新探测,避免"5 秒全拒"循环。
    ///
    /// 必须校验 `probe_started_at` 与当前在途探测发起时刻完全一致，
    /// 防止超时旧探测的迟到 `logging` 误释放新一轮 HalfOpen 的在途探测槽位。
    pub fn abandon_probe(&mut self, probe_started_at: Option<Instant>) {
        if self.state == BreakerState::HalfOpen
            && self.recovery.probe_in_flight
            && probe_started_at.is_some()
            && self.recovery.current_probe_started_at() == probe_started_at
        {
            self.recovery.reset_probe();
        }
    }

    /// 导出请求热路径所需的只读状态视图。
    pub fn view(&self) -> BreakerView {
        BreakerView {
            state: self.state,
            open_until: self.recovery.open_until(),
            probe_in_flight: self.recovery.probe_in_flight,
            probe_started_at: self.recovery.probe_started_at,
            probe_timeout: self.recovery.probe_timeout,
            window_clean: self.state == BreakerState::Closed && self.window.is_full_and_clean(),
            window_has_errors: self.state == BreakerState::Closed && self.window.has_errors(),
            sliding_window_size: self.window.thresholds.sliding_window_size,
            slow_call_duration_ms: self.slow_call_duration_ms,
        }
    }

    pub fn on_request(&mut self, now: Instant) -> bool {
        match self.state {
            BreakerState::Open => {
                if self.recovery.check_cooldown(now) {
                    // 冷却到期:迁移至 HalfOpen,本次请求作为首个探测放行
                    log::info!("熔断降级插件: 冷却到期，放行探测请求，开始探测上游服务健康度");
                    self.state = BreakerState::HalfOpen;
                    self.recovery.enter_half_open(now);
                    true
                } else {
                    // Open 态每请求打 warn 会刷屏(熔断期间请求速率即日志速率,
                    // 与 rate_limit 拒绝路径降级 debug 同口径;降级量由
                    // PLUGIN_SHORT_CIRCUITS 指标与 503 响应承载)。
                    log::debug!("熔断降级插件: 熔断器处于开启 (Open) 状态，请求已被降级短路拦截");
                    false
                }
            }
            BreakerState::HalfOpen => {
                if self.recovery.probe_in_flight {
                    if self.recovery.check_probe_timeout(now) {
                        // 探测超时,视为失败回退至 Open,本次请求短路
                        log::warn!(
                            "熔断降级插件: 半开 (HalfOpen) 状态下探测请求超时未返回，重新切回开启 (Open) 状态"
                        );
                        self.state = BreakerState::Open;
                        self.recovery.enter_open(now);
                    } else {
                        log::debug!(
                            "熔断降级插件: 半开 (HalfOpen) 状态下探测请求进行中，后续请求暂被短路拦截"
                        );
                    }
                    false
                } else {
                    // 无在途探测,放行新探测
                    log::info!("熔断降级插件: 放行探测请求，开始探测上游服务健康度");
                    self.recovery.record_probe_start(now);
                    true
                }
            }
            BreakerState::Closed => true,
        }
    }

    /// 记录一次调用结果。
    ///
    /// `probe_started_at`:本次响应若属于 HalfOpen 探测请求,为放行时快照的
    /// 在途探测发起时刻(由 request_filter 放行探测时从
    /// `recovery.current_probe_started_at()` 快照进 `PluginCtx::protocol_states` 中的 `BreakerProbeState`);
    /// 非探测请求为 None。响应不携带请求身份,两类非当前探测的响应必须忽略:
    /// 1. **Closed 时期遗留的慢请求**(慢上游正是熔断器最需要应对的场景)其响应
    ///    可能在 Open→冷却→HalfOpen 期间到达——若误当探测结果:释放真实探测的
    ///    槽位、把遗留请求的耗时计入探测成功数、或由遗留失败重新打开熔断器;
    /// 2. **上一轮已超时探测的迟到响应**:探测 A 超时回退 Open(enter_open 清空
    ///    探测槽)后冷却到期、新探测 B 已放行,此刻 A 的响应才到达——其快照是
    ///    A 的发起时刻,与当前在途探测 B 不一致。旧实现仅凭布尔 is_probe 无法
    ///    区分,迟到响应会释放 B 的槽位(单探测不变量破坏)、按过期信息记账
    ///    (上游已恢复却被重新打开)。快照比对不一致即忽略。
    pub fn on_response(
        &mut self,
        is_failure: bool,
        duration_ms: u64,
        now: Instant,
        probe_started_at: Option<Instant>,
    ) {
        let is_slow = duration_ms >= self.slow_call_duration_ms;
        match self.state {
            BreakerState::Closed => {
                self.window.record_call(is_failure, is_slow);
                if self.window.should_open() {
                    let (fail_rate, slow_rate) = self.window.current_rates();
                    log::warn!(
                        "熔断降级插件: 异常率超限 (当前失败率: {:.2}%, 慢调用率: {:.2}%)，熔断器变迁为开启 (Open) 状态",
                        fail_rate * 100.0,
                        slow_rate * 100.0
                    );
                    self.state = BreakerState::Open;
                    self.recovery.enter_open(now);
                    self.window.clear();
                }
            }
            BreakerState::HalfOpen => {
                // 归属校验:非探测请求(None)或快照与当前在途探测不一致的
                // 迟到响应(遗留请求 / 已超时探测的迟到响应),一律忽略,
                // 不得释放探测槽、不得计入探测成功数、不得触发重开。
                if probe_started_at.is_none()
                    || probe_started_at != self.recovery.current_probe_started_at()
                {
                    log::debug!(
                        "熔断降级插件: 半开 (HalfOpen) 状态收到非当前探测的响应(遗留请求或过期探测迟到),忽略"
                    );
                    return;
                }
                // 探测请求已返回,释放探测槽
                self.recovery.reset_probe();
                if is_failure || is_slow {
                    log::warn!(
                        "熔断降级插件: 半开 (HalfOpen) 状态下的探测请求再次遭遇失败或慢调用，重新切回开启 (Open) 状态"
                    );
                    self.state = BreakerState::Open;
                    self.recovery.enter_open(now);
                } else {
                    let success_count = self.recovery.record_success();
                    if success_count >= self.half_open_success_threshold {
                        log::info!(
                            "熔断降级插件: 探测成功次数达标，熔断器恢复闭合进入关闭 (Closed) 状态"
                        );
                        self.state = BreakerState::Closed;
                        self.window.clear();
                    }
                }
            }
            BreakerState::Open => {}
        }
    }
}
