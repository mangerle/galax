pub mod recovery;
pub mod state_machine;
pub mod statistics;

pub use recovery::RecoveryManager;
pub use state_machine::{BreakerRuntime, BreakerState};
pub use statistics::{BreakerThresholds, CallRecord, SlidingWindow};

use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// HalfOpen 状态恢复到 Closed 所需的连续探测成功次数(默认 3)。
    pub half_open_success_threshold: usize,
    pub fallback_status: u16,
    pub fallback_body: String,
}

pub struct CircuitBreakerPlugin {
    fallback_status: u16,
    fallback_body: bytes::Bytes,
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
            fallback_body: bytes::Bytes::from(params.fallback_body),
            runtime: Mutex::new(BreakerRuntime::new(
                thresholds,
                params.wait_duration_in_open_state,
                params.slow_call_duration_ms,
                params.probe_timeout,
                params.half_open_success_threshold,
            )),
        }
    }
}

#[async_trait]
impl GatewayPlugin for CircuitBreakerPlugin {
    fn name(&self) -> &str {
        "CircuitBreaker"
    }

    async fn request_filter(
        &self,
        _session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        // 同一把锁内完成状态判定与探测快照:放行探测时把在途探测的发起时刻
        // 快照进 ctx,响应侧据此区分「本轮在途探测的响应」与「已超时探测的
        // 迟到响应」(见 ctx.breaker_probe_started_at 与 on_response)。
        let (allow, is_probe, probe_started_at) = {
            let mut rt = self.runtime.lock();
            let allow = rt.on_request(Instant::now());
            (
                allow,
                rt.state == BreakerState::HalfOpen,
                rt.recovery.current_probe_started_at(),
            )
        };
        if !allow {
            return Ok(PluginAction::ShortCircuit {
                status: self.fallback_status,
                body: self.fallback_body.clone(),
                headers: None,
            });
        }
        // 标记本请求是否作为 HalfOpen 探测被放行:响应侧据此判定响应归属,
        // 避免 Closed 时期遗留的慢请求响应在 HalfOpen 期间被误当作探测结果
        // (见 ctx.breaker_probe 与 on_response 的 probe_started_at 参数)。
        ctx.breaker_probe = is_probe;
        ctx.breaker_probe_started_at = probe_started_at;

        Ok(PluginAction::Continue)
    }

    /// fail_to_proxy 阶段:连接拒绝/超时等未产生响应的错误同样计入失败。
    /// 否则上游整体宕机(连接层故障)时熔断器统计不到失败,无法 Open,
    /// 每次请求都直连死上游;HalfOpen 探测连接失败也只能靠超时回退。
    ///
    /// 调用侧(core)已保证本回调只在「上游从未响应且错误源在上游侧」时触发
    /// (见 handle_fail_to_proxy),此处仅需区分探测与非探测请求的响应归属。
    async fn on_proxy_error(&self, ctx: &mut GatewayCtx) -> anyhow::Result<()> {
        let duration_ms = ctx
            .upstream_start
            .or(ctx.request_start)
            .map(|start| start.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let mut rt = self.runtime.lock();
        rt.on_response(
            true,
            duration_ms,
            Instant::now(),
            ctx.breaker_probe_started_at,
        );
        Ok(())
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let status = upstream_response.status.as_u16();

        // 1. 获取代理耗时:以 upstream_start(请求体读完、发往上游的时刻)为起点,
        //    不混入客户端上传请求体的时间——慢客户端大 body 上传不再误判为慢调用。
        //    upstream_request_filter 未触发(短路等路径)时回退到 request_start。
        let duration_ms = ctx
            .upstream_start
            .or(ctx.request_start)
            .map(|start| start.elapsed().as_millis() as u64)
            .unwrap_or(0);

        // 2. 失败判定(5xx);慢调用判定交给 on_response 内部(用 slow_call_duration_ms)
        let is_failure = status >= 500;

        {
            let mut rt = self.runtime.lock();
            rt.on_response(
                is_failure,
                duration_ms,
                Instant::now(),
                ctx.breaker_probe_started_at,
            );
        }

        Ok(())
    }

    /// logging 阶段:回收「探测请求被后续插件短路」的悬挂探测槽。
    ///
    /// 探测请求在 request_filter 被放行(probe_in_flight=true)后,若插件链上
    /// 排在熔断器之后的插件(限流/鉴权等)短路了该请求,core 直接写短路响应
    /// 返回,response_filter 与 on_proxy_error 都不会执行——探测槽只能等
    /// check_probe_timeout(默认 5s)超时才释放,期间整条路由拒绝全部流量,
    /// 即使上游已经完全恢复。短路不反映上游健康度:释放槽位但不计成功/失败,
    /// 保持 HalfOpen,下一个请求成为新探测。logging 阶段对每个请求都会执行
    /// (含短路路径),而正常路径(有响应/有上游错误)已在此前释放探测槽,
    /// 此处对 probe_in_flight=false 是无操作。
    async fn logging(&self, _session: &mut Session, ctx: &mut GatewayCtx) {
        // 归属校验与响应侧一致:仅当本请求快照的探测发起时刻与熔断器当前在途
        // 探测一致时才放弃该探测——若期间探测已超时回退、新探测已放行,短路
        // 的是旧探测请求,放弃当前探测会误放行并发探测(单探测不变量破坏)。
        if ctx.breaker_probe && ctx.short_circuited {
            let mut rt = self.runtime.lock();
            if ctx.breaker_probe_started_at.is_some()
                && ctx.breaker_probe_started_at == rt.recovery.current_probe_started_at()
            {
                log::warn!(
                    "熔断降级插件: 探测请求被后续插件短路(未到达上游),放弃本次探测结果,下个请求重新探测"
                );
                rt.abandon_probe();
            }
        }
    }
}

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
    /// HalfOpen 状态恢复到 Closed 所需的连续探测成功次数,默认 3。
    /// 大流量服务可调小(1 次成功即恢复),小流量服务可调大(更多样本)。
    pub half_open_success_threshold: Option<usize>,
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
        // HalfOpen 恢复阈值默认 3 次连续探测成功;0 会使恢复判定永不达标
        // (record_success 恒 < 阈值,熔断器卡死在 HalfOpen),构建期拒绝。
        let half_open_success_threshold = config.half_open_success_threshold.unwrap_or(3);
        if half_open_success_threshold == 0 {
            anyhow::bail!(
                "熔断器配置无效: half_open_success_threshold(0) 必须大于 0,为 0 时 HalfOpen 永不恢复"
            );
        }
        let fallback_status = config.fallback_status.unwrap_or(503);
        let fallback_body = config.fallback_body.unwrap_or_else(|| {
            "{\"error\": \"Service Unavailable\", \"message\": \"服务熔断降级中,请稍后再试\"}"
                .to_string()
        });

        // 配置校验:窗口或最小调用数为 0 时熔断器静默失效——窗口 0 使
        // record_call 立即淘汰全部记录,should_open 恒 false;最小调用数 0
        // 使首次失败即熔断。构建期拒绝,与 mock/fault_injection 的 1xx 校验同级。
        if sliding_window_size == 0 {
            anyhow::bail!(
                "熔断器配置无效: sliding_window_size(0) 必须大于 0,窗口为 0 时熔断判定恒不触发"
            );
        }
        if minimum_number_of_calls == 0 {
            anyhow::bail!(
                "熔断器配置无效: minimum_number_of_calls(0) 必须大于 0,为 0 时首次失败即熔断"
            );
        }
        // minimum_number_of_calls 大于 sliding_window_size 时,
        // 滑动窗口永不可达最小调用数,Closed→Open 永不触发,熔断器形同虚设。
        if minimum_number_of_calls > sliding_window_size {
            anyhow::bail!(
                "熔断器配置无效: minimum_number_of_calls({minimum_number_of_calls}) \
                 大于 sliding_window_size({sliding_window_size}),\
                 会导致 Closed→Open 永不触发"
            );
        }
        // 失败率/慢调用率阈值必须是 0.0..=1.0 的有限数:>1.0、负值或 NaN
        // 会使熔断判定恒不触发(熔断器形同虚设)或恒触发(全量降级),
        // 配置错误必须在构建期暴露而非运行时静默失效。
        for (name, v) in [
            ("failure_rate_threshold", failure_rate_threshold),
            ("slow_call_rate_threshold", slow_call_rate_threshold),
        ] {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                anyhow::bail!("熔断器配置无效: {name}({v}) 必须在 0.0..=1.0 范围内");
            }
        }
        // fallback_status 是熔断降级对外呈现的状态码:2xx 会把降级响应包装成
        // 成功,客户端与监控均无感知,熔断语义被完全掩盖;1xx 是信息性响应、
        // 无 body 语义,作为最终响应下发会让客户端解析错乱(mock/fault_injection
        // 已拒绝 1xx,此处对齐)。仅允许 3xx-5xx。
        if !(300..600).contains(&fallback_status) {
            anyhow::bail!(
                "熔断器配置无效: fallback_status({fallback_status}) 必须在 300..=599 范围内,\
                 2xx 会让降级被当作成功、1xx 无响应体语义"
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
            half_open_success_threshold,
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
            3,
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
        assert!(rt.recovery.open_since.is_none());
        assert!(rt.window.records.is_empty());
        assert_eq!(rt.recovery.half_open_success_count, 0);
        assert!(!rt.recovery.probe_in_flight);
        assert!(rt.recovery.probe_started_at.is_none());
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
        rt.recovery.open_since = Some(open_time);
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
        rt.recovery.open_since = Some(open_time);
        // 冷却到期:过 16 秒,窗口 15 秒
        let probe_now = open_time + Duration::from_secs(16);
        assert!(rt.on_request(probe_now), "冷却到期应放行探测");
        assert_eq!(rt.state, BreakerState::HalfOpen);
        assert_eq!(
            rt.recovery.half_open_success_count, 0,
            "进入 HalfOpen 应重置探测成功计数"
        );
        assert!(rt.recovery.probe_in_flight, "进入 HalfOpen 应标记探测在途");
        assert_eq!(rt.recovery.probe_started_at, Some(probe_now));
    }

    #[test]
    fn test_on_request_open_at_cooldown_boundary_starts_probe() {
        let mut rt = make_runtime();
        let open_time = Instant::now();
        rt.state = BreakerState::Open;
        rt.recovery.open_since = Some(open_time);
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
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        // 探测在途且未超时(仅过 100ms,超时 1000ms)
        assert!(
            !rt.on_request(started + Duration::from_millis(100)),
            "探测在途应短路"
        );
        assert_eq!(rt.state, BreakerState::HalfOpen, "未超时不应变迁状态");
        assert!(rt.recovery.probe_in_flight, "探测仍在途");
    }

    #[test]
    fn test_on_request_halfopen_probe_timeout_reopens() {
        let mut rt = make_runtime();
        let started = Instant::now();
        rt.state = BreakerState::HalfOpen;
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        // 探测超时(过 2000ms,超时 1000ms)
        let now = started + Duration::from_millis(2000);
        assert!(!rt.on_request(now), "探测超时应短路本次请求");
        assert_eq!(rt.state, BreakerState::Open, "探测超时应回退 Open");
        assert_eq!(rt.recovery.open_since, Some(now));
        assert!(!rt.recovery.probe_in_flight, "回退 Open 应释放探测槽");
        assert!(rt.recovery.probe_started_at.is_none());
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
            3,
        );
        let started = Instant::now();
        rt.state = BreakerState::HalfOpen;
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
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
        assert!(rt.recovery.probe_in_flight);
        assert_eq!(rt.recovery.probe_started_at, Some(now));
    }

    // ====================== on_response: Closed 分支 ======================

    #[test]
    fn test_on_response_closed_below_min_calls_stays_closed() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 最小调用数 4,仅记录 3 次失败,不应迁移
        for _ in 0..3 {
            rt.on_response(true, FAST_MS, now, None);
        }
        assert_eq!(rt.state, BreakerState::Closed);
        assert_eq!(rt.window.records.len(), 3);
    }

    #[test]
    fn test_on_response_closed_failure_rate_exceeds_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,3 次失败(75% > 50%),均不慢
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(
            rt.recovery.open_since,
            Some(now),
            "迁移至 Open 应记录 open_since"
        );
        assert!(rt.window.records.is_empty(), "进入 Open 应清空滑动窗口");
    }

    #[test]
    fn test_on_response_closed_slow_rate_exceeds_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,2 次慢调用(50% >= 50%),均非失败
        rt.on_response(false, SLOW_MS, now, None);
        rt.on_response(false, SLOW_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        assert_eq!(rt.state, BreakerState::Open);
    }

    #[test]
    fn test_on_response_closed_below_thresholds_stays_closed() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 4 次调用,1 次失败 1 次慢(各 25% < 50%),不迁移
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(false, SLOW_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        assert_eq!(rt.state, BreakerState::Closed);
    }

    #[test]
    fn test_on_response_closed_failure_rate_at_threshold_opens() {
        let mut rt = make_runtime();
        let now = Instant::now();
        // 边界:4 次调用,2 次失败(50% >= 50%)应迁移
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(true, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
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
            3,
        );
        let now = Instant::now();
        // 2 条"既失败又慢" + 2 条正常:
        // 双标记计入 fail_rate → fail_rate=0.5(达 0.5),slow_rate=0.5(未达 0.9) → 迁移
        rt.on_response(true, SLOW_MS, now, None);
        rt.on_response(true, SLOW_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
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
            3,
        );
        let now = Instant::now();
        // 2 条"既失败又慢" + 2 条正常:
        // 双标记计入 slow_rate → slow_rate=0.5(达 0.5),fail_rate=0.5(未达 0.9) → 迁移
        rt.on_response(true, SLOW_MS, now, None);
        rt.on_response(true, SLOW_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
        rt.on_response(false, FAST_MS, now, None);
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
        rt.on_response(false, 1000, now, None);
        assert!(
            rt.window.records.back().unwrap().is_slow,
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
            3,
        );
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now, None); // 第 1 条:失败(将被淘汰)
        rt.on_response(false, FAST_MS, now, None); // 第 2 条:成功
        rt.on_response(true, FAST_MS, now, None); // 第 3 条:失败 -> 淘汰第 1 条
        assert_eq!(rt.window.records.len(), 2, "滑动窗口应淘汰超出部分");
        assert!(
            !rt.window.records.front().unwrap().is_failure,
            "应淘汰最旧记录,front 为第 2 条(成功)"
        );
        assert!(rt.window.records.back().unwrap().is_failure);
    }

    // ====================== on_response: HalfOpen 分支 ======================

    #[test]
    fn test_on_response_halfopen_failure_reopens() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let started = Instant::now();
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now, Some(started));
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(rt.recovery.open_since, Some(now));
        assert!(!rt.recovery.probe_in_flight, "探测返回应释放探测槽");
    }

    /// 回归:Closed 时期遗留请求(非探测)的响应在 HalfOpen 期间到达时,
    /// 不得触碰探测状态机——旧实现无条件走探测分支:释放真实探测的槽位、
    /// 把遗留请求的耗时/结果计入探测,上游已恢复却可能被遗留失败重新打开。
    #[test]
    fn test_on_response_halfopen_legacy_response_ignored() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let started = Instant::now();
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        rt.recovery.half_open_success_count = 0;
        let now = Instant::now();

        // 遗留请求的失败响应:不得重开熔断器
        rt.on_response(true, FAST_MS, now, None);
        assert_eq!(rt.state, BreakerState::HalfOpen, "遗留失败不得重开熔断器");
        assert!(
            rt.recovery.probe_in_flight,
            "遗留响应不得释放真实探测的槽位"
        );
        assert_eq!(rt.recovery.half_open_success_count, 0);

        // 遗留请求的慢响应:同样不得重开
        rt.on_response(false, SLOW_MS, now, None);
        assert_eq!(rt.state, BreakerState::HalfOpen, "遗留慢调用不得重开熔断器");
        assert!(rt.recovery.probe_in_flight, "遗留响应不得释放探测槽");

        // 遗留请求的成功响应:不得计入探测成功数
        rt.on_response(false, FAST_MS, now, None);
        assert_eq!(
            rt.recovery.half_open_success_count, 0,
            "遗留成功不得计入探测成功数"
        );
        assert_eq!(rt.state, BreakerState::HalfOpen);

        // 真实探测随后返回:状态机保持正常运转(成功计 1,释放探测槽)
        rt.on_response(false, FAST_MS, now, Some(started));
        assert_eq!(
            rt.recovery.half_open_success_count, 1,
            "真实探测成功应正常计数"
        );
        assert!(!rt.recovery.probe_in_flight, "真实探测返回应释放探测槽");
        assert_eq!(rt.state, BreakerState::HalfOpen);
    }

    /// 回归:上一轮已超时探测的迟到响应不得窃取新一轮探测的槽位。
    /// 探测 A 超时回退 Open → 冷却到期新探测 B 放行 → A 的响应此刻才到,
    /// 其快照(A 的发起时刻)与当前在途探测 B 不一致:不得释放 B 的槽位、
    /// 不得按过期信息重开熔断器或计入探测成功数。
    #[test]
    fn test_on_response_halfopen_stale_probe_response_ignored() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        // 探测 A 的发起时刻(与当前在途探测 B 不同)
        let stale_started = Instant::now();
        // 当前在途探测 B
        let current_started = stale_started + Duration::from_secs(1);
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(current_started);
        rt.recovery.half_open_success_count = 0;
        let now = Instant::now();

        // 迟到失败响应:不得重开熔断器、不得释放 B 的槽位
        rt.on_response(true, FAST_MS, now, Some(stale_started));
        assert_eq!(rt.state, BreakerState::HalfOpen, "迟到失败不得重开熔断器");
        assert!(
            rt.recovery.probe_in_flight,
            "迟到响应不得释放当前探测 B 的槽位"
        );
        assert_eq!(rt.recovery.half_open_success_count, 0);

        // 迟到成功响应:不得计入探测成功数
        rt.on_response(false, FAST_MS, now, Some(stale_started));
        assert_eq!(
            rt.recovery.half_open_success_count, 0,
            "迟到成功不得计入探测成功数"
        );
        assert!(rt.recovery.probe_in_flight, "迟到响应不得释放探测槽");

        // B 自身响应到达:正常记账
        rt.on_response(false, FAST_MS, now, Some(current_started));
        assert_eq!(
            rt.recovery.half_open_success_count, 1,
            "当前探测 B 的响应应正常计数"
        );
        assert!(!rt.recovery.probe_in_flight, "B 返回应释放探测槽");
        assert_eq!(rt.state, BreakerState::HalfOpen);
    }

    #[test]
    fn test_on_response_halfopen_slow_call_reopens() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let started = Instant::now();
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        let now = Instant::now();
        rt.on_response(false, SLOW_MS, now, Some(started));
        assert_eq!(rt.state, BreakerState::Open);
    }

    /// 回归:探测请求被后续插件短路(未到达上游)时,logging 阶段必须释放
    /// 探测槽——否则槽位悬挂,后续请求被短路 5 秒直到 check_probe_timeout。
    #[test]
    fn test_abandon_probe_releases_slot_keeps_halfopen() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(Instant::now());
        let now = Instant::now();

        // 短路前:探测在途,所有请求被拒
        assert!(!rt.on_request(now), "探测在途应短路");

        // 短路发生后放弃探测:释放槽位
        rt.abandon_probe();
        assert!(!rt.recovery.probe_in_flight, "放弃探测应释放探测槽");
        assert_eq!(
            rt.state,
            BreakerState::HalfOpen,
            "放弃探测不计成功/失败,保持 HalfOpen,下个请求成为新探测"
        );

        // 下个请求可正常放行为新探测
        assert!(rt.on_request(now), "槽位释放后应放行新探测");
        assert!(rt.recovery.probe_in_flight);
    }

    #[test]
    fn test_abandon_probe_noop_outside_halfopen() {
        // 非 HalfOpen 或槽位已释放时必须是无操作:不得触碰已恢复的状态机
        let mut rt = make_runtime();
        rt.abandon_probe(); // Closed
        assert_eq!(rt.state, BreakerState::Closed);

        rt.state = BreakerState::Open;
        rt.recovery.probe_in_flight = true;
        rt.abandon_probe(); // Open(状态机不应被改动)
        assert_eq!(rt.state, BreakerState::Open);
        assert!(
            rt.recovery.probe_in_flight,
            "非 HalfOpen 状态不得触碰探测槽(保持原值)"
        );
    }

    #[test]
    fn test_on_response_halfopen_success_increments_count() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let started = Instant::now();
        rt.recovery.probe_in_flight = true;
        rt.recovery.probe_started_at = Some(started);
        let now = Instant::now();
        rt.on_response(false, FAST_MS, now, Some(started));
        assert_eq!(rt.recovery.half_open_success_count, 1);
        assert_eq!(rt.state, BreakerState::HalfOpen, "未达 3 次应保持 HalfOpen");
        assert!(
            !rt.recovery.probe_in_flight,
            "探测返回应释放探测槽,允许下个探测"
        );
    }

    #[test]
    fn test_on_response_halfopen_success_reaches_threshold_closes() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let now = Instant::now();
        // 探测需串行:每次 on_response 释放探测槽,下一次(重新武装后)才放行新探测。
        // 每次响应的快照必须与当时在途探测的发起时刻一致——响应侧按快照归属校验。
        for _ in 0..3 {
            let started = now;
            rt.recovery.probe_in_flight = true;
            rt.recovery.probe_started_at = Some(started);
            rt.on_response(false, FAST_MS, now, Some(started));
        }
        assert_eq!(rt.state, BreakerState::Closed, "3 次探测成功应恢复 Closed");
        assert!(rt.window.records.is_empty(), "恢复 Closed 应清空记录");
    }

    #[test]
    fn test_on_response_halfopen_success_below_threshold_stays_halfopen() {
        let mut rt = make_runtime();
        rt.state = BreakerState::HalfOpen;
        let now = Instant::now();
        for _ in 0..2 {
            let started = now;
            rt.recovery.probe_in_flight = true;
            rt.recovery.probe_started_at = Some(started);
            rt.on_response(false, FAST_MS, now, Some(started));
        }
        assert_eq!(
            rt.state,
            BreakerState::HalfOpen,
            "仅 2 次成功应保持 HalfOpen"
        );
        assert_eq!(rt.recovery.half_open_success_count, 2);
    }

    // ====================== on_response: Open 分支 ======================

    #[test]
    fn test_on_response_open_is_noop() {
        let mut rt = make_runtime();
        rt.state = BreakerState::Open;
        let open_time = Instant::now();
        rt.recovery.open_since = Some(open_time);
        let now = Instant::now();
        rt.on_response(true, FAST_MS, now, None);
        assert_eq!(rt.state, BreakerState::Open);
        assert_eq!(
            rt.recovery.open_since,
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
            rt.on_response(true, FAST_MS, now, None);
        }
        assert_eq!(rt.state, BreakerState::Open);

        // 2. Open -> HalfOpen:冷却到期,放行首个探测
        now += Duration::from_secs(16);
        assert!(rt.on_request(now), "冷却到期应放行探测");
        assert!(rt.recovery.probe_in_flight);

        // 3. HalfOpen 期间第二个请求应短路(单探测语义)
        assert!(!rt.on_request(now), "探测在途应短路后续请求");

        // 4. 首个探测成功,释放探测槽
        rt.on_response(false, FAST_MS, now, Some(now));
        assert!(!rt.recovery.probe_in_flight);

        // 5. 串行完成剩余 2 次探测,恢复 Closed
        rt.on_request(now); // 第 2 次探测
        rt.on_response(false, FAST_MS, now, Some(now));
        rt.on_request(now); // 第 3 次探测
        rt.on_response(false, FAST_MS, now, Some(now));
        assert_eq!(rt.state, BreakerState::Closed);
    }

    #[test]
    fn test_halfopen_probe_timeout_reopens_then_recools() {
        let mut rt = make_runtime();
        let mut now = Instant::now();

        // 进入 Open
        for _ in 0..4 {
            rt.on_response(true, FAST_MS, now, None);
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
            half_open_success_threshold: None,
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

    /// 回归:失败率/慢调用率阈值越界(>1.0/负值/NaN)与 2xx fallback_status
    /// 必须在构建期拒绝,运行时静默失效最隐蔽。
    #[test]
    fn test_create_with_config_rejects_invalid_thresholds_and_fallback() {
        // 阈值 > 1.0
        let config = CircuitBreakerConfig {
            failure_rate_threshold: Some(1.5),
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: None,
            minimum_number_of_calls: None,
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: None,
            fallback_body: None,
        };
        let err = CircuitBreakerPlugin::create_with_config(config)
            .err()
            .expect("阈值越界应拒绝");
        assert!(format!("{err}").contains("failure_rate_threshold"));

        // NaN 阈值
        let config = CircuitBreakerConfig {
            failure_rate_threshold: Some(f64::NAN),
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: None,
            minimum_number_of_calls: None,
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: None,
            fallback_body: None,
        };
        assert!(
            CircuitBreakerPlugin::create_with_config(config).is_err(),
            "NaN 阈值必须拒绝"
        );

        // 2xx fallback_status:降级响应被当作成功,熔断语义被掩盖
        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: None,
            minimum_number_of_calls: None,
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: Some(200),
            fallback_body: None,
        };
        let err = CircuitBreakerPlugin::create_with_config(config)
            .err()
            .expect("2xx fallback_status 应拒绝");
        assert!(format!("{err}").contains("fallback_status"));

        // 1xx fallback_status:信息性响应无 body 语义,与 mock/fault_injection 对齐拒绝
        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: None,
            minimum_number_of_calls: None,
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: Some(100),
            fallback_body: None,
        };
        let err = CircuitBreakerPlugin::create_with_config(config)
            .err()
            .expect("1xx fallback_status 应拒绝");
        assert!(format!("{err}").contains("fallback_status"));

        // 退化配置:窗口/最小调用数为 0 时熔断器静默失效,必须构建期拒绝
        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: Some(0),
            minimum_number_of_calls: None,
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: None,
            fallback_body: None,
        };
        let err = CircuitBreakerPlugin::create_with_config(config)
            .err()
            .expect("sliding_window_size=0 应拒绝");
        assert!(format!("{err}").contains("sliding_window_size"));

        let config = CircuitBreakerConfig {
            failure_rate_threshold: None,
            slow_call_rate_threshold: None,
            slow_call_duration_ms: None,
            sliding_window_size: Some(10),
            minimum_number_of_calls: Some(0),
            wait_duration_in_open_state: None,
            probe_timeout_ms: None,
            half_open_success_threshold: None,
            fallback_status: None,
            fallback_body: None,
        };
        let err = CircuitBreakerPlugin::create_with_config(config)
            .err()
            .expect("minimum_number_of_calls=0 应拒绝");
        assert!(format!("{err}").contains("minimum_number_of_calls"));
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
            half_open_success_threshold: None,
            fallback_status: None,
            fallback_body: None,
        };
        assert!(CircuitBreakerPlugin::create_with_config(config).is_ok());
    }
}
