use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use parking_lot::Mutex;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

struct CallRecord {
    is_failure: bool,
    is_slow: bool,
}

/// 熔断器 Closed 状态下的判定阈值集合。
struct BreakerThresholds {
    failure_rate_threshold: f64,
    slow_call_rate_threshold: f64,
    sliding_window_size: usize,
    minimum_number_of_calls: usize,
}

/// 熔断器运行时:持有状态机当前状态与其(不可变)配置参数。
///
/// 将配置内聚于此,使 [`on_request`](BreakerRuntime::on_request) /
/// [`on_response`](BreakerRuntime::on_response) 的签名只剩"随请求而变"的输入
/// (当前时刻、本次调用结果),方法不再接收配置参数,调用点更简洁。
struct BreakerRuntime {
    // ── 运行时状态 ──
    state: BreakerState,
    open_since: Option<Instant>,
    records: VecDeque<CallRecord>,
    half_open_success_count: usize,
    /// HalfOpen 状态下是否已有探测请求在途。
    ///
    /// 进入 HalfOpen 时(由 on_request 触发)置 true,探测请求到达 on_response 时置 false。
    /// 保证 HalfOpen 状态下同时只放行一个探测请求,避免雪崩式试探上游。
    probe_in_flight: bool,
    /// 在途探测的发起时刻,用于探测超时判定。
    ///
    /// 探测请求若未在 [`probe_timeout`](Self::probe_timeout) 内返回(上游连接失败等
    /// 导致 response_filter 未触发),下一次 on_request 会据此判定超时并回退至 Open,
    /// 避免熔断器永久卡死在 HalfOpen。
    probe_started_at: Option<Instant>,
    // ── 配置(构造时确定,不可变)──
    thresholds: BreakerThresholds,
    wait_duration: Duration,
    /// 慢调用耗时阈值(毫秒)。请求返回后,耗时超过此值判为"慢调用"(失败信号)。
    slow_call_duration_ms: u64,
    /// HalfOpen 探测超时阈值。探测请求发出后超过此值仍未返回(response_filter 未触发),
    /// 视为探测失败,回退 Open。与 `slow_call_duration_ms` 语义不同:后者针对"返回了但慢",
    /// 本字段针对"没返回"。
    probe_timeout: Duration,
}

impl BreakerRuntime {
    fn new(
        thresholds: BreakerThresholds,
        wait_duration: Duration,
        slow_call_duration_ms: u64,
        probe_timeout: Duration,
    ) -> Self {
        Self {
            state: BreakerState::Closed,
            open_since: None,
            records: VecDeque::new(),
            half_open_success_count: 0,
            probe_in_flight: false,
            probe_started_at: None,
            thresholds,
            wait_duration,
            slow_call_duration_ms,
            probe_timeout,
        }
    }

    /// request_filter 阶段的状态机决策。
    ///
    /// 返回 `true` 放行请求,`false` 触发短路拦截。日志在本方法内记录(持锁),
    /// 因为 `parking_lot::Mutex` 是用户态快锁、log 通常为异步入队,持锁期间 I/O
    /// 开销在微秒级,不值得为把它移到锁外而引入事件枚举增加概念负担。
    ///
    /// `now` 由 filter 层注入而非内部调用 `Instant::now()`,使冷却与探测超时迁移
    /// 可确定性单测。
    fn on_request(&mut self, now: Instant) -> bool {
        match self.state {
            BreakerState::Open => {
                if let Some(open_time) = self.open_since
                    && now.duration_since(open_time) >= self.wait_duration
                {
                    // 冷却到期:迁移至 HalfOpen,本次请求作为首个探测放行
                    log::info!("熔断降级插件: 冷却到期,放行探测请求,开始探测上游服务健康度");
                    self.state = BreakerState::HalfOpen;
                    self.half_open_success_count = 0;
                    self.probe_in_flight = true;
                    self.probe_started_at = Some(now);
                    true
                } else {
                    log::warn!("熔断降级插件: 熔断器正处于 [Open] 开启状态,请求触发降级短路拦截");
                    false
                }
            }
            BreakerState::HalfOpen => {
                if self.probe_in_flight {
                    if let Some(started) = self.probe_started_at
                        && now.duration_since(started) >= self.probe_timeout
                    {
                        // 探测超时,视为失败回退至 Open,本次请求短路
                        log::warn!(
                            "熔断降级插件: [HalfOpen] 探测请求超时未返回,重新切回 [Open] 状态"
                        );
                        self.state = BreakerState::Open;
                        self.open_since = Some(now);
                        self.probe_in_flight = false;
                        self.probe_started_at = None;
                    } else {
                        log::debug!("熔断降级插件: [HalfOpen] 探测请求进行中,后续请求暂被短路拦截");
                    }
                    false
                } else {
                    // 无在途探测,放行新探测
                    log::info!("熔断降级插件: 放行探测请求,开始探测上游服务健康度");
                    self.probe_in_flight = true;
                    self.probe_started_at = Some(now);
                    true
                }
            }
            BreakerState::Closed => true,
        }
    }

    /// response_filter 阶段的状态机迁移。
    ///
    /// `duration_ms` 由 filter 层依据请求耗时计算后传入,本方法内部用 `slow_call_duration_ms`
    /// 判定 `is_slow`,使慢调用阈值配置完全收进 self;`now` 注入用于设置迁移至 Open 时的 `open_since`。
    fn on_response(&mut self, is_failure: bool, duration_ms: u64, now: Instant) {
        let is_slow = duration_ms >= self.slow_call_duration_ms;
        match self.state {
            BreakerState::Closed => {
                self.records.push_back(CallRecord {
                    is_failure,
                    is_slow,
                });
                if self.records.len() > self.thresholds.sliding_window_size {
                    self.records.pop_front();
                }

                if self.records.len() >= self.thresholds.minimum_number_of_calls {
                    let total = self.records.len() as f64;
                    let failures = self.records.iter().filter(|r| r.is_failure).count() as f64;
                    let slow_calls = self.records.iter().filter(|r| r.is_slow).count() as f64;

                    let fail_rate = failures / total;
                    let slow_rate = slow_calls / total;

                    if fail_rate >= self.thresholds.failure_rate_threshold
                        || slow_rate >= self.thresholds.slow_call_rate_threshold
                    {
                        log::warn!(
                            "熔断降级插件: 异常率超限 (当前失败率: {:.2}%, 慢调用率: {:.2}%),熔断器变迁为 [Open] 状态",
                            fail_rate * 100.0,
                            slow_rate * 100.0
                        );
                        self.state = BreakerState::Open;
                        self.open_since = Some(now);
                        self.records.clear();
                    }
                }
            }
            BreakerState::HalfOpen => {
                // 探测请求已返回,释放探测槽
                self.probe_in_flight = false;
                self.probe_started_at = None;
                if is_failure || is_slow {
                    log::warn!(
                        "熔断降级插件: [HalfOpen] 状态下的探测请求再次遭遇失败或慢调用,重新切回 [Open] 状态"
                    );
                    self.state = BreakerState::Open;
                    self.open_since = Some(now);
                } else {
                    self.half_open_success_count += 1;
                    if self.half_open_success_count >= 3 {
                        log::info!(
                            "熔断降级插件: 探测成功次数达标,熔断器恢复闭合进入 [Closed] 状态"
                        );
                        self.state = BreakerState::Closed;
                        self.records.clear();
                    }
                }
            }
            BreakerState::Open => {}
        }
    }
}

/// 熔断器配置参数
pub struct CircuitBreakerParams {
    pub failure_rate_threshold: f64,
    pub slow_call_rate_threshold: f64,
    pub slow_call_duration_ms: u64,
    pub sliding_window_size: usize,
    pub minimum_number_of_calls: usize,
    pub wait_duration_in_open_state: Duration,
    /// HalfOpen 探测超时阈值。与 `slow_call_duration_ms` 语义不同:
    /// 后者判定"请求返回了但慢",本字段判定"探测请求未返回"。
    pub probe_timeout: Duration,
    pub fallback_status: u16,
    pub fallback_body: String,
}

pub struct CircuitBreakerPlugin {
    fallback_status: u16,
    fallback_body: String,
    runtime: Mutex<BreakerRuntime>,
}

impl CircuitBreakerPlugin {
    pub fn new(params: CircuitBreakerParams) -> Self {
        let thresholds = BreakerThresholds {
            failure_rate_threshold: params.failure_rate_threshold,
            slow_call_rate_threshold: params.slow_call_rate_threshold,
            sliding_window_size: params.sliding_window_size,
            minimum_number_of_calls: params.minimum_number_of_calls,
        };
        Self {
            fallback_status: params.fallback_status,
            fallback_body: params.fallback_body,
            runtime: Mutex::new(BreakerRuntime::new(
                thresholds,
                params.wait_duration_in_open_state,
                params.slow_call_duration_ms,
                params.probe_timeout,
            )),
        }
    }
}

#[async_trait]
impl GatewayPlugin for CircuitBreakerPlugin {
    fn name(&self) -> &str {
        "CircuitBreaker"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<PluginAction> {
        let allow = {
            let mut rt = self.runtime.lock();
            rt.on_request(Instant::now())
        };
        if !allow {
            return Ok(PluginAction::ShortCircuit {
                status: self.fallback_status,
                body: self.fallback_body.clone(),
                headers: None,
            });
        }

        // 注入当前毫秒时间戳以计算代理耗时
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        let _ = session
            .req_header_mut()
            .insert_header("X-Gateway-Start-Time", now_ms.to_string());

        Ok(PluginAction::Continue)
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> anyhow::Result<()> {
        let status = upstream_response.status.as_u16();

        // 1. 获取耗时
        let start_time_ms = session
            .req_header()
            .headers
            .get("X-Gateway-Start-Time")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u128>().ok());

        let duration_ms = if let Some(start) = start_time_ms {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if now >= start {
                (now - start) as u64
            } else {
                0
            }
        } else {
            0
        };

        // 2. 失败判定(5xx);慢调用判定交给 on_response 内部(用 slow_call_duration_ms)
        let is_failure = status >= 500;

        {
            let mut rt = self.runtime.lock();
            rt.on_response(is_failure, duration_ms, Instant::now());
        }

        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct CircuitBreakerConfig {
    pub failure_rate_threshold: Option<f64>,
    pub slow_call_rate_threshold: Option<f64>,
    pub slow_call_duration_ms: Option<u64>,
    pub sliding_window_size: Option<usize>,
    pub minimum_number_of_calls: Option<usize>,
    pub wait_duration_in_open_state: Option<u64>, // 秒
    /// HalfOpen 探测超时(毫秒)。未配置时默认 5000ms。
    pub probe_timeout_ms: Option<u64>,
    pub fallback_status: Option<u16>,
    pub fallback_body: Option<String>,
}

impl GatewayPluginWithConfig for CircuitBreakerPlugin {
    type Config = CircuitBreakerConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let failure_rate_threshold = config.failure_rate_threshold.unwrap_or(0.5);
        let slow_call_rate_threshold = config.slow_call_rate_threshold.unwrap_or(0.5);
        let slow_call_duration_ms = config.slow_call_duration_ms.unwrap_or(1000);
        let sliding_window_size = config.sliding_window_size.unwrap_or(20);
        let minimum_number_of_calls = config.minimum_number_of_calls.unwrap_or(10);
        let wait_duration_in_open_state =
            Duration::from_secs(config.wait_duration_in_open_state.unwrap_or(15));
        // 探测超时默认 5 秒:上游 5 秒未响应基本可判定未恢复,又不至于让 HalfOpen 卡死太久
        let probe_timeout = Duration::from_millis(config.probe_timeout_ms.unwrap_or(5000));
        let fallback_status = config.fallback_status.unwrap_or(503);
        let fallback_body = config.fallback_body.unwrap_or_else(|| {
            "{\"error\": \"Service Unavailable\", \"message\": \"服务熔断降级中,请稍后再试\"}"
                .to_string()
        });

        // 配置校验:minimum_number_of_calls 大于 sliding_window_size 时,
        // 滑动窗口永不可达最小调用数,Closed→Open 永不触发,熔断器形同虚设。
        if minimum_number_of_calls > sliding_window_size {
            anyhow::bail!(
                "熔断器配置无效: minimum_number_of_calls({minimum_number_of_calls}) \
                 大于 sliding_window_size({sliding_window_size}),\
                 会导致 Closed→Open 永不触发"
            );
        }

        Ok(Arc::new(CircuitBreakerPlugin::new(CircuitBreakerParams {
            failure_rate_threshold,
            slow_call_rate_threshold,
            slow_call_duration_ms,
            sliding_window_size,
            minimum_number_of_calls,
            wait_duration_in_open_state,
            probe_timeout,
            fallback_status,
            fallback_body,
        })))
    }
}

inventory::submit! {
    &AutoPluginCreator::<CircuitBreakerPlugin>::new("CircuitBreaker") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 默认阈值:失败率/慢调用率均 50%,滑动窗口 4,最小调用数 4。
    fn thresholds() -> BreakerThresholds {
        BreakerThresholds {
            failure_rate_threshold: 0.5,
            slow_call_rate_threshold: 0.5,
            sliding_window_size: 4,
            minimum_number_of_calls: 4,
        }
    }

    /// 默认运行时:阈值见 [`thresholds`],冷却 15s,慢调用阈值 1000ms,探测超时 1000ms。
    /// 探测超时与慢调用阈值取相同值仅为测试方便,生产环境两者独立配置。
    fn make_runtime() -> BreakerRuntime {
        BreakerRuntime::new(
            thresholds(),
            Duration::from_secs(15),
            1000,
            Duration::from_millis(1000),
        )
    }

    /// 慢调用耗时常量(>= slow_call_duration_ms=1000 即判为慢)。
    const SLOW_MS: u64 = 2000;
    /// 非慢调用耗时常量。
    const FAST_MS: u64 = 0;

    // ====================== BreakerRuntime::new ======================

    #[test]
    fn test_runtime_new_starts_closed() {
        let rt = make_runtime();
        assert_eq!(rt.state, BreakerState::Closed);
        assert!(rt.open_since.is_none());
        assert!(rt.records.is_empty());
        assert_eq!(rt.half_open_success_count, 0);
        assert!(!rt.probe_in_flight);
        assert!(rt.probe_started_at.is_none());
    }

    // ====================== on_request ======================

    #[test]
    fn test_on_request_closed_allows() {
        let mut rt = make_runtime();
        let now = Instant::now();
        assert!(rt.on_request(now), "Closed 状态应放行");
    }

    #[test]
    fn test_on_request_open_before_cooldown_short_circuits() {
        let mut rt = make_runtime();
        let open_time = Instant::now();
        rt.state = BreakerState::Open;
        rt.open_since = Some(open_time);
        // 冷却未到:仅过 1 秒,窗口 15 秒
        assert!(
            !rt.on_request(open_time + Duration::from_secs(1)),
            "冷却未到应短路"
        );
        assert_eq!(rt.state, BreakerState::Open, "冷却未到时状态不应变迁");
    }

    #[test]
    fn test_on_request_open_after_cooldown_starts_probe() {
        let mut rt = make_runtime();
        let open_time = Instant::now();
        rt.state = BreakerState::Open;
        rt.open_since = Some(open_time);
        // 冷却到期:过 16 秒,窗口 15 秒
        let probe_now = open_time + Duration::from_secs(16);
        assert!(rt.on_request(probe_now), "冷却到期应放行探测");
        assert_eq!(rt.state, BreakerState::HalfOpen);
        assert_eq!(
            rt.half_open_success_count, 0,
            "进入 HalfOpen 应重置探测成功计数"
        );
        assert!(rt.probe_in_flight, "进入 HalfOpen 应标记探测在途");
        assert_eq!(rt.probe_started_at, Some(probe_now));
    }

    #[test]
    fn test_on_request_open_at_cooldown_boundary_starts_probe() {
        let mut rt = make_runtime();
        let open_time = Instant::now();
        rt.state = BreakerState::Open;
        rt.open_since = Some(open_time);
        // 边界:恰好等于冷却时长(>= 判定,应迁移)
        assert!(
            rt.on_request(open_time + Duration::from_secs(15)),
            "边界(恰好等于冷却时长)应放行探测"
        );
        assert_eq!(rt.state, BreakerState::HalfOpen);
    }

    #[test]
    fn test_on_request_halfopen_probe_in_flight_short_circuits() {
        let mut rt = make_runtime();
        let started = Instant::now();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        rt.probe_started_at = Some(started);
        // 探测在途且未超时(仅过 100ms,超时 1000ms)
        assert!(
            !rt.on_request(started + Duration::from_millis(100)),
            "探测在途应短路"
        );
        assert_eq!(rt.state, BreakerState::HalfOpen, "未超时不应变迁状态");
        assert!(rt.probe_in_flight, "探测仍在途");
    }

    #[test]
    fn test_on_request_halfopen_probe_timeout_reopens() {
        let mut rt = make_runtime();
        let started = Instant::now();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        rt.probe_started_at = Some(started);
        // 探测超时(过 2000ms,超时 1000ms)
        let now = started + Duration::from_millis(2000);
        assert!(!rt.on_request(now), "探测超时应短路本次请求");
        assert_eq!(rt.state, BreakerState::Open, "探测超时应回退 Open");
        assert_eq!(rt.open_since, Some(now));
        assert!(!rt.probe_in_flight, "回退 Open 应释放探测槽");
        assert!(rt.probe_started_at.is_none());
    }

    /// 验证 probe_timeout 独立于 slow_call_duration_ms:
    /// probe_timeout=5000ms 而 slow_call_duration_ms=1000ms,过 2000ms 不应触发探测超时。
    #[test]
    fn test_on_request_halfopen_probe_timeout_independent_of_slow_call_duration() {
        let mut rt = BreakerRuntime::new(
            thresholds(),
            Duration::from_secs(15),
            1000,                        // slow_call_duration_ms
            Duration::from_millis(5000), // probe_timeout
        );
        let started = Instant::now();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        rt.probe_started_at = Some(started);
        // 过 2000ms:超过 slow_call_duration_ms(1000)但未超 probe_timeout(5000),不应超时
        assert!(!rt.on_request(started + Duration::from_millis(2000)));
        assert_eq!(
            rt.state,
            BreakerState::HalfOpen,
            "未达 probe_timeout 不应回退,即使已超 slow_call_duration_ms"
        );
        // 过 5000ms:达 probe_timeout,回退 Open
        assert!(!rt.on_request(started + Duration::from_millis(5000)));
        assert_eq!(rt.state, BreakerState::Open, "达 probe_timeout 应回退 Open");
    }

    #[test]
    fn test_on_request_halfopen_no_probe_starts_probe() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        // probe_in_flight = false(前一个探测已成功返回,等待下一个探测)
        let now = Instant::now();
        assert!(rt.on_request(now), "无在途探测应放行新探测");
        assert!(rt.probe_in_flight);
        assert_eq!(rt.probe_started_at, Some(now));
    }

    // ====================== on_response: Closed 分支 ======================

    #[test]
    fn test_on_response_closed_below_min_calls_stays_closed() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 最小调用数 4,仅记录 3 次失败,不应迁移
        for _ in 0..3 {
            rt.on_response(true, FAST_MS, now);
        }
        assert_eq!(rt.state, BreakerState::Closed);
        assert_eq!(rt.records.len(), 3);
    }

    #[test]
    fn test_on_response_closed_failure_rate_exceeds_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,3 次失败(75% > 50%),均不慢
        rt.on_response(true, FAST_MS, now);
        rt.on_response(true, FAST_MS, now);
        rt.on_response(true, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(rt.open_since, Some(now), "迁移至 Open 应记录 open_since");
        assert!(rt.records.is_empty(), "进入 Open 应清空滑动窗口");
    }

    #[test]
    fn test_on_response_closed_slow_rate_exceeds_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,2 次慢调用(50% >= 50%),均非失败
        rt.on_response(false, SLOW_MS, now);
        rt.on_response(false, SLOW_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Open);
    }

    #[test]
    fn test_on_response_closed_below_thresholds_stays_closed() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,1 次失败 1 次慢(各 25% < 50%),不迁移
        rt.on_response(true, FAST_MS, now);
        rt.on_response(false, SLOW_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Closed);
    }

    #[test]
    fn test_on_response_closed_failure_rate_at_threshold_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 边界:4 次调用,2 次失败(50% >= 50%)应迁移
        rt.on_response(true, FAST_MS, now);
        rt.on_response(true, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(
            rt.state,
            BreakerState::Open,
            "fail_rate == threshold(>=)应触发迁移"
        );
    }

    /// 验证"既失败又慢"的记录被计入失败率。
    /// 用慢调用率阈值 0.9 排除 slow_rate 触发,只有 fail_rate 达 0.5 才迁移。
    /// 若双标记未计入 fail_rate(实现 bug),fail_rate=0 → 不迁移。
    #[test]
    fn test_on_response_closed_double_marked_counts_as_failure() {
        let mut rt = BreakerRuntime::new(
            BreakerThresholds {
                failure_rate_threshold: 0.5,
                slow_call_rate_threshold: 0.9,
                sliding_window_size: 4,
                minimum_number_of_calls: 4,
            },
            Duration::from_secs(15),
            1000,
            Duration::from_millis(1000),
        );
        let now = Instant::now();
        // 2 条"既失败又慢" + 2 条正常:
        // 双标记计入 fail_rate → fail_rate=0.5(达 0.5),slow_rate=0.5(未达 0.9) → 迁移
        rt.on_response(true, SLOW_MS, now);
        rt.on_response(true, SLOW_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(
            rt.state,
            BreakerState::Open,
            "双标记记录应计入 fail_rate,触发迁移"
        );
    }

    /// 验证"既失败又慢"的记录被计入慢调用率(与上一用例对称)。
    #[test]
    fn test_on_response_closed_double_marked_counts_as_slow() {
        let mut rt = BreakerRuntime::new(
            BreakerThresholds {
                failure_rate_threshold: 0.9,
                slow_call_rate_threshold: 0.5,
                sliding_window_size: 4,
                minimum_number_of_calls: 4,
            },
            Duration::from_secs(15),
            1000,
            Duration::from_millis(1000),
        );
        let now = Instant::now();
        // 2 条"既失败又慢" + 2 条正常:
        // 双标记计入 slow_rate → slow_rate=0.5(达 0.5),fail_rate=0.5(未达 0.9) → 迁移
        rt.on_response(true, SLOW_MS, now);
        rt.on_response(true, SLOW_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(
            rt.state,
            BreakerState::Open,
            "双标记记录应计入 slow_rate,触发迁移"
        );
    }

    #[test]
    fn test_on_response_closed_slow_at_boundary_counts_as_slow() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 边界:duration_ms 恰好等于 slow_call_duration_ms(1000),应判为慢(>=)
        rt.on_response(false, 1000, now);
        assert!(
            rt.records.back().unwrap().is_slow,
            "duration_ms == 阈值应判为慢"
        );
    }

    #[test]
    fn test_on_response_closed_sliding_window_evicts_oldest() {
        // 窗口 2、最小调用数设高(10),避免触发迁移,专注验证淘汰语义
        let mut rt = BreakerRuntime::new(
            BreakerThresholds {
                sliding_window_size: 2,
                minimum_number_of_calls: 10,
                failure_rate_threshold: 1.0,
                slow_call_rate_threshold: 1.0,
            },
            Duration::from_secs(15),
            1000,
            Duration::from_millis(1000),
        );
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now); // 第 1 条:失败(将被淘汰)
        rt.on_response(false, FAST_MS, now); // 第 2 条:成功
        rt.on_response(true, FAST_MS, now); // 第 3 条:失败 -> 淘汰第 1 条
        assert_eq!(rt.records.len(), 2, "滑动窗口应淘汰超出部分");
        assert!(
            !rt.records.front().unwrap().is_failure,
            "应淘汰最旧记录,front 为第 2 条(成功)"
        );
        assert!(rt.records.back().unwrap().is_failure);
    }

    // ====================== on_response: HalfOpen 分支 ======================

    #[test]
    fn test_on_response_halfopen_failure_reopens() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        rt.probe_started_at = Some(Instant::now());
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(rt.open_since, Some(now));
        assert!(!rt.probe_in_flight, "探测返回应释放探测槽");
    }

    #[test]
    fn test_on_response_halfopen_slow_call_reopens() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        let now = Instant::now();
        rt.on_response(false, SLOW_MS, now);
        assert_eq!(rt.state, BreakerState::Open);
    }

    #[test]
    fn test_on_response_halfopen_success_increments_count() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        rt.probe_in_flight = true;
        let now = Instant::now();
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.half_open_success_count, 1);
        assert_eq!(rt.state, BreakerState::HalfOpen, "未达 3 次应保持 HalfOpen");
        assert!(!rt.probe_in_flight, "探测返回应释放探测槽,允许下个探测");
    }

    #[test]
    fn test_on_response_halfopen_success_reaches_threshold_closes() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let now = Instant::now();
        // 探测需串行:每次 on_response 释放探测槽,下一次 on_request 才能放行新探测
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Closed, "3 次探测成功应恢复 Closed");
        assert!(rt.records.is_empty(), "恢复 Closed 应清空记录");
    }

    #[test]
    fn test_on_response_halfopen_success_below_threshold_stays_halfopen() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let now = Instant::now();
        rt.on_response(false, FAST_MS, now);
        rt.on_response(false, FAST_MS, now);
        assert_eq!(
            rt.state,
            BreakerState::HalfOpen,
            "仅 2 次成功应保持 HalfOpen"
        );
        assert_eq!(rt.half_open_success_count, 2);
    }

    // ====================== on_response: Open 分支 ======================

    #[test]
    fn test_on_response_open_is_noop() {
        let mut rt = make_runtime();
        rt.state = BreakerState::Open;
        let open_time = Instant::now();
        rt.open_since = Some(open_time);
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(
            rt.open_since,
            Some(open_time),
            "Open 状态下 response 不应改动 open_since"
        );
    }

    // ====================== 端到端状态机迁移(含单探测语义)======================

    #[test]
    fn test_full_cycle_closed_open_halfopen_closed() {
        let mut rt = make_runtime();
        let mut now = Instant::now();

        // 1. Closed -> Open:4 次全失败(100%)
        for _ in 0..4 {
            rt.on_response(true, FAST_MS, now);
        }
        assert_eq!(rt.state, BreakerState::Open);

        // 2. Open -> HalfOpen:冷却到期,放行首个探测
        now += Duration::from_secs(16);
        assert!(rt.on_request(now), "冷却到期应放行探测");
        assert!(rt.probe_in_flight);

        // 3. HalfOpen 期间第二个请求应短路(单探测语义)
        assert!(!rt.on_request(now), "探测在途应短路后续请求");

        // 4. 首个探测成功,释放探测槽
        rt.on_response(false, FAST_MS, now);
        assert!(!rt.probe_in_flight);

        // 5. 串行完成剩余 2 次探测,恢复 Closed
        rt.on_request(now); // 第 2 次探测
        rt.on_response(false, FAST_MS, now);
        rt.on_request(now); // 第 3 次探测
        rt.on_response(false, FAST_MS, now);
        assert_eq!(rt.state, BreakerState::Closed);
    }

    #[test]
    fn test_halfopen_probe_timeout_reopens_then_recools() {
        let mut rt = make_runtime();
        let mut now = Instant::now();

        // 进入 Open
        for _ in 0..4 {
            rt.on_response(true, FAST_MS, now);
        }
        assert_eq!(rt.state, BreakerState::Open);

        // 冷却到期转 HalfOpen,放行探测
        now += Duration::from_secs(16);
        assert!(rt.on_request(now));

        // 探测未返回且超时,下次请求触发回退 Open
        now += Duration::from_millis(2000);
        assert!(!rt.on_request(now), "探测超时应短路");
        assert_eq!(rt.state, BreakerState::Open);

        // 立即请求应短路(冷却未到)
        assert!(!rt.on_request(now), "Open 冷却未到应短路");

        // 再次冷却到期,可重新放行探测
        now += Duration::from_secs(16);
        assert!(rt.on_request(now), "再次冷却到期应放行探测");
        assert_eq!(rt.state, BreakerState::HalfOpen);
    }

    // ====================== 配置校验 ======================

    #[test]
    fn test_create_with_config_rejects_min_above_size() {
        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: Some(10),
            minimum_number_of_calls: Some(20), // 大于 size
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            fallback_status: None,
            fallback_body: None,
        };
        let result = CircuitBreakerPlugin::create_with_config(config);
        let err = result.err().expect("应返回错误");
        assert!(
            format!("{err}").contains("minimum_number_of_calls"),
            "错误信息应指明冲突字段"
        );
    }

    #[test]
    fn test_create_with_config_accepts_min_equal_size() {
        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: Some(10),
            minimum_number_of_calls: Some(10), // 等于 size,允许
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            fallback_status: None,
            fallback_body: None,
        };
        assert!(CircuitBreakerPlugin::create_with_config(config).is_ok());
    }
}
