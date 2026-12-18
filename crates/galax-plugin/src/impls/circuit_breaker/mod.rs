pub mod recovery;
pub mod state_machine;
pub mod statistics;

#[cfg(test)]
mod tests;

pub use recovery::RecoveryManager;
pub use state_machine::{BreakerRuntime, BreakerState};
pub use statistics::{BreakerThresholds, CallRecord, SlidingWindow};

use crate::context::{PluginCtx, UpstreamInfo};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use state_machine::BreakerView;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub use galax_plugin_schema::circuit_breaker::*;

struct BreakerFallback {
    status: u16,
    body: bytes::Bytes,
}

/// 按线程分片的正常快成功计数器：每线程固定映射一个 64 字节对齐分片，
/// 消除高并发窗口填充期所有核心写同一原子导致的缓存行乒乓。
#[repr(align(64))]
struct CleanSuccessShard(AtomicUsize);

struct ShardedCleanSuccesses {
    shards: [CleanSuccessShard; CLEAN_SUCCESS_SHARD_COUNT],
}

const CLEAN_SUCCESS_SHARD_COUNT: usize = 16;

impl ShardedCleanSuccesses {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| CleanSuccessShard(AtomicUsize::new(0))),
        }
    }

    #[inline]
    fn shard_index() -> usize {
        thread_local! {
            static CURRENT_SHARD: usize = {
                static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
                NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % CLEAN_SUCCESS_SHARD_COUNT
            };
        }
        CURRENT_SHARD.with(|index| *index)
    }

    /// 在当前线程分片累加并返回该分片累计值，供调用方判断是否达到批量刷盘阈值。
    #[inline]
    fn increment(&self) -> usize {
        self.shards[Self::shard_index()]
            .0
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    /// 汇总并清空全部分片计数。
    fn drain(&self) -> usize {
        let mut total = 0usize;
        for shard in &self.shards {
            total = total.saturating_add(shard.0.swap(0, Ordering::AcqRel));
        }
        total
    }

    /// 清空全部分片计数（状态离开 Closed 时调用）。
    fn reset(&self) {
        for shard in &self.shards {
            shard.0.store(0, Ordering::Relaxed);
        }
    }
}

pub struct CircuitBreakerPlugin {
    fallback: BreakerFallback,
    runtime: Mutex<BreakerRuntime>,
    /// Closed 态下正常快成功请求的分片批量计数器，消除冷启动及窗口填充期的
    /// 全量互斥锁串行化与跨核单原子缓存行争用。
    clean_successes: ShardedCleanSuccesses,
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
            clean_successes: ShardedCleanSuccesses::new(),
            view: ArcSwap::new(Arc::new(view)),
        }
    }

    /// 将无锁累计的正常快成功次数批量同步回滑动窗口（仅 Closed 态生效）。
    fn flush_clean_into(&self, runtime: &mut BreakerRuntime) {
        let drained = self.clean_successes.drain();
        if drained > 0 && runtime.state == BreakerState::Closed {
            runtime.window.record_clean_batch(drained);
        }
    }

    fn publish_view(&self, runtime: &BreakerRuntime) {
        if runtime.state != BreakerState::Closed {
            self.clean_successes.reset();
        }
        let next = runtime.view();
        if **self.view.load() != next {
            self.view.store(Arc::new(next));
        }
    }
}
impl GatewayPlugin for CircuitBreakerPlugin {
    fn name(&self) -> &'static str {
        META.name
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
            .upstream_start()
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
            .upstream_start()
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        // 高并发免锁快路径：
        // 1. 窗口已满且纯净（window_clean == true）：零原子零锁直接放行；
        // 2. Closed 态正常快成功（!is_failure && duration < slow_threshold）：
        //    先无锁递增当前线程分片 clean_successes；仅当累计达到一个完整窗口时才尝试
        //    非阻塞 try_lock() 刷盘，避免窗口内存在异常记录时每个成功请求都抢锁重算视图；
        //    编码/慢调用与错误路径会先批量 flush 再记账，保证判定窗口始终准确。
        if !is_failure {
            let view = self.view.load();
            if view.window_clean && duration_ms < view.slow_call_duration_ms {
                return Ok(());
            }
            if view.state == BreakerState::Closed && duration_ms < view.slow_call_duration_ms {
                let pending = self.clean_successes.increment();
                if pending >= view.sliding_window_size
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
        if ctx.upstream_start().is_some() {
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

impl GatewayPluginWithConfig for CircuitBreakerPlugin {
    type Config = CircuitBreakerConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let params = parse_circuit_breaker_params(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(CircuitBreakerPlugin::new(params)))
    }
}

crate::register_plugin!(
    CircuitBreakerPlugin,
    galax_plugin_schema::circuit_breaker::META
);
