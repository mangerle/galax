pub mod recovery;
pub mod state_machine;
pub mod statistics;

#[cfg(test)]
mod tests;

pub use recovery::RecoveryManager;
pub use state_machine::{BreakerRuntime, BreakerState};
pub use statistics::{BreakerThresholds, CallRecord, SlidingWindow};

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use state_machine::BreakerView;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 熔断器配置参数
pub struct CircuitBreakerParams {
    pub failure_rate_threshold: f64,
    pub slow_call_rate_threshold: f64,
    pub slow_call_duration_ms: u64,
    pub sliding_window_size: usize,
    pub minimum_number_of_calls: usize,
    pub wait_duration_in_open_state: Duration,
    pub probe_timeout: Duration,
    pub half_open_success_threshold: usize,
    pub fallback_status: u16,
    pub fallback_body: String,
}

struct BreakerFallback {
    status: u16,
    body: bytes::Bytes,
}

pub struct CircuitBreakerPlugin {
    fallback: BreakerFallback,
    runtime: Mutex<BreakerRuntime>,
    /// Closed 态下正常快成功请求的免锁批量计数器，消除冷启动及偶发异常后的全量互斥锁串行化。
    clean_successes: AtomicUsize,
    /// 请求热路径无锁读取的状态视图，由状态机变更后发布。
    view: ArcSwap<BreakerView>,
}

impl CircuitBreakerPlugin {
    pub fn new(params: CircuitBreakerParams) -> Self {
        let thresholds = BreakerThresholds {
            failure_rate_threshold: params.failure_rate_threshold,
            slow_call_rate_threshold: params.slow_call_rate_threshold,
            sliding_window_size: params.sliding_window_size,
            minimum_number_of_calls: params.minimum_number_of_calls,
        };
        let runtime = BreakerRuntime::new(state_machine::BreakerRuntimeConfig {
            thresholds,
            wait_duration: params.wait_duration_in_open_state,
            slow_call_duration_ms: params.slow_call_duration_ms,
            probe_timeout: params.probe_timeout,
            half_open_success_threshold: params.half_open_success_threshold,
        });
        let view = runtime.view();
        Self {
            fallback: BreakerFallback {
                status: params.fallback_status,
                body: bytes::Bytes::from(params.fallback_body),
            },
            runtime: Mutex::new(runtime),
            clean_successes: AtomicUsize::new(0),
            view: ArcSwap::new(Arc::new(view)),
        }
    }

    /// 将无锁累计的正常快成功次数批量同步回滑动窗口（仅 Closed 态生效）。
    fn flush_clean_into(&self, runtime: &mut BreakerRuntime) {
        let drained = self.clean_successes.swap(0, Ordering::AcqRel);
        if drained > 0 && runtime.state == BreakerState::Closed {
            runtime.window.record_clean_batch(drained);
        }
    }

    fn publish_view(&self, runtime: &BreakerRuntime) {
        if runtime.state != BreakerState::Closed {
            self.clean_successes.store(0, Ordering::Relaxed);
        }
        let next = runtime.view();
        if **self.view.load() != next {
            self.view.store(Arc::new(next));
        }
    }
}
impl GatewayPlugin for CircuitBreakerPlugin {
    fn name(&self) -> &'static str {
        "CircuitBreaker"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
            | PluginPhases::ON_PROXY_ERROR
            | PluginPhases::RESPONSE_FILTER
            | PluginPhases::LOGGING
    }

    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let view = self.view.load();
            if view.state == BreakerState::Closed {
                return Ok(PluginAction::Continue);
            }
            let now = Instant::now();
            let (allow, is_probe, probe_started_at) = match view.fast_decision(now) {
                Some(allow) => (allow, false, None),
                None => {
                    let mut rt = self.runtime.lock();
                    self.flush_clean_into(&mut rt);
                    let allow = rt.on_request(now);
                    let snapshot = (
                        allow,
                        rt.state == BreakerState::HalfOpen,
                        rt.recovery.current_probe_started_at(),
                    );
                    self.publish_view(&rt);
                    snapshot
                }
            };
            if !allow {
                let fb = &self.fallback;
                return Ok(PluginAction::ShortCircuit {
                    status: fb.status,
                    body: fb.body.clone(),
                    headers: None,
                    reason: Some(Cow::Borrowed("熔断器处于开启(Open)状态，触发降级短路")),
                });
            }
            if is_probe {
                ctx.set_state(BreakerProbeState {
                    started_at: probe_started_at,
                });
            } else {
                let _ = ctx.take_state::<BreakerProbeState>();
            }
            Ok(PluginAction::Continue)
        })())
    }

    fn on_proxy_error(&self, ctx: &mut PluginCtx) -> crate::PluginResult<()> {
        let duration_ms = ctx
            .upstream_start
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let probe_snapshot = ctx
            .get_state::<BreakerProbeState>()
            .and_then(|s| s.started_at);
        let mut runtime = self.runtime.lock();
        self.flush_clean_into(&mut runtime);
        runtime.on_response(true, duration_ms, Instant::now(), probe_snapshot);
        self.publish_view(&runtime);
        Ok(())
    }

    fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let is_failure = upstream_response.status.is_server_error();
        let duration_ms = ctx
            .upstream_start
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        // 高并发免锁快路径：
        // 1. 窗口已满且纯净（window_clean == true）：零原子零锁直接放行；
        // 2. Closed 态正常快成功（!is_failure && duration < slow_threshold）：
        //    先无锁递增 clean_successes；仅当需要促进滑窗淘汰旧错或凑满窗口时才尝试非阻塞 try_lock() 刷盘，
        //    争用发生时直接跳过锁，交由获锁线程或后续非争用请求批量合并写入。
        if !is_failure {
            let view = self.view.load();
            if view.window_clean && duration_ms < view.slow_call_duration_ms {
                return Ok(());
            }
            if view.state == BreakerState::Closed && duration_ms < view.slow_call_duration_ms {
                let pending = self.clean_successes.fetch_add(1, Ordering::Relaxed) + 1;
                if (view.window_has_errors || pending >= view.sliding_window_size)
                    && let Some(mut runtime) = self.runtime.try_lock()
                {
                    self.flush_clean_into(&mut runtime);
                    self.publish_view(&runtime);
                }
                return Ok(());
            }
        }
        let probe_snapshot = ctx
            .get_state::<BreakerProbeState>()
            .and_then(|s| s.started_at);
        let mut runtime = self.runtime.lock();
        self.flush_clean_into(&mut runtime);
        runtime.on_response(is_failure, duration_ms, Instant::now(), probe_snapshot);
        self.publish_view(&runtime);
        Ok(())
    }

    fn logging(&self, _session: &mut Session, ctx: &mut PluginCtx) {
        if ctx.upstream_start.is_some() {
            return;
        }
        if let Some(probe) = ctx.take_state::<BreakerProbeState>() {
            let mut runtime = self.runtime.lock();
            runtime.abandon_probe(probe.started_at);
            self.publish_view(&runtime);
        }
    }
}

/// 熔断器半开探测请求的上下文快照，通过 `PluginCtx::slot_states` 隔离保存。
#[derive(Debug, Clone, Copy)]
pub(crate) struct BreakerProbeState {
    started_at: Option<Instant>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CircuitBreakerConfig {
    pub failure_rate_threshold: Option<f64>,
    pub slow_call_rate_threshold: Option<f64>,
    pub slow_call_duration_ms: Option<u64>,
    pub sliding_window_size: Option<usize>,
    pub minimum_number_of_calls: Option<usize>,
    pub wait_duration_in_open_state: Option<u64>,
    pub probe_timeout_ms: Option<u64>,
    pub half_open_success_threshold: Option<usize>,
    pub fallback_status: Option<u16>,
    pub fallback_body: Option<String>,
}

fn parse_circuit_breaker_params(
    config: CircuitBreakerConfig,
) -> anyhow::Result<CircuitBreakerParams> {
    let failure_rate_threshold = config.failure_rate_threshold.unwrap_or(0.5);
    let slow_call_rate_threshold = config.slow_call_rate_threshold.unwrap_or(0.5);
    let slow_call_duration_ms = config.slow_call_duration_ms.unwrap_or(1000);
    let sliding_window_size = config.sliding_window_size.unwrap_or(20);
    let minimum_number_of_calls = config.minimum_number_of_calls.unwrap_or(10);
    let wait_duration_in_open_state =
        Duration::from_secs(config.wait_duration_in_open_state.unwrap_or(15));
    let probe_timeout = Duration::from_millis(config.probe_timeout_ms.unwrap_or(5000));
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
    if minimum_number_of_calls > sliding_window_size {
        anyhow::bail!(
            "熔断器配置无效: minimum_number_of_calls({minimum_number_of_calls}) \
             大于 sliding_window_size({sliding_window_size}),\
             会导致 Closed→Open 永不触发"
        );
    }
    for (name, v) in [
        ("failure_rate_threshold", failure_rate_threshold),
        ("slow_call_rate_threshold", slow_call_rate_threshold),
    ] {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            anyhow::bail!("熔断器配置无效: {name}({v}) 必须在 0.0..=1.0 范围内");
        }
    }
    if !(300..600).contains(&fallback_status) {
        anyhow::bail!(
            "熔断器配置无效: fallback_status({fallback_status}) 必须在 300..=599 范围内,\
             2xx 会让降级被当作成功、1xx 无响应体语义"
        );
    }

    Ok(CircuitBreakerParams {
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
    })
}

impl GatewayPluginWithConfig for CircuitBreakerPlugin {
    type Config = CircuitBreakerConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        parse_circuit_breaker_params(config)
            .map(|_| ())
            .map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let params = parse_circuit_breaker_params(config)?;
        Ok(Arc::new(CircuitBreakerPlugin::new(params)))
    }
}

crate::register_plugin!(
    CircuitBreakerPlugin,
    "CircuitBreaker",
    "熔断降级 (CircuitBreaker)",
    "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
    "security"
);
