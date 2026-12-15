pub mod controller;
#[cfg(test)]
mod tests;

pub use controller::{AdaptiveController, ControllerConfig, RequestPriority};

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeaders,
};
use http::HeaderValue;
use http::header::RETRY_AFTER;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

pub use galax_plugin_schema::adaptive_concurrency::*;

static GLOBAL_CPU_BITS: AtomicU32 = AtomicU32::new(0);

/// 全局 CPU 采样器共享状态。
#[derive(Default)]
struct CpuSamplerState {
    leases: usize,
    stop: Option<Arc<AtomicBool>>,
    thread: Option<Thread>,
    handle: Option<JoinHandle<()>>,
}

static CPU_SAMPLER: LazyLock<parking_lot::Mutex<CpuSamplerState>> =
    LazyLock::new(|| parking_lot::Mutex::new(CpuSamplerState::default()));

/// CPU 采样器租约。最后一个租约释放时负责停止并回收后台线程。
struct CpuSamplerLease {
    active: bool,
}

impl Drop for CpuSamplerLease {
    fn drop(&mut self) {
        if self.active {
            release_cpu_sampler();
        }
    }
}

fn run_cpu_sampler(stop: Arc<AtomicBool>) {
    let mut sys = match sysinfo::System::new() {
        Ok(s) => s,
        Err(e) => {
            log::warn!(
                "初始化系统 CPU 采样器失败，自适应并发 CPU 过载保护已降级: {:?}",
                e
            );
            GLOBAL_CPU_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
            return;
        }
    };
    sys.refresh_cpu_usage();
    GLOBAL_CPU_BITS.store(sys.global_cpu_usage().to_bits(), Ordering::Relaxed);
    while !stop.load(Ordering::Acquire) {
        std::thread::park_timeout(Duration::from_millis(500));
        if stop.load(Ordering::Acquire) {
            break;
        }
        sys.refresh_cpu_usage();
        GLOBAL_CPU_BITS.store(sys.global_cpu_usage().to_bits(), Ordering::Relaxed);
    }
}

/// 获取一个 CPU 采样器租约；首个租约负责启动线程。
fn acquire_cpu_sampler() -> std::io::Result<CpuSamplerLease> {
    let mut state = CPU_SAMPLER.lock();
    if state.handle.is_none() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let handle = std::thread::Builder::new()
            .name("galax-cpu-sampler".to_string())
            .spawn(move || run_cpu_sampler(stop_for_thread))?;
        let thread = handle.thread().clone();
        state.stop = Some(stop);
        state.thread = Some(thread);
        state.handle = Some(handle);
    }
    state.leases = state.leases.saturating_add(1);
    Ok(CpuSamplerLease { active: true })
}

/// 释放一个 CPU 采样器租约；最后一个租约负责唤醒并回收线程。
fn release_cpu_sampler() {
    let sampler = {
        let mut state = CPU_SAMPLER.lock();
        state.leases = state.leases.saturating_sub(1);
        if state.leases != 0 {
            return;
        }
        let stop = state.stop.take();
        let thread = state.thread.take();
        let handle = state.handle.take();
        stop.zip(thread).zip(handle)
    };
    if let Some(((stop, thread), handle)) = sampler {
        stop.store(true, Ordering::Release);
        thread.unpark();
        GLOBAL_CPU_BITS.store(0, Ordering::Relaxed);
        // 若在 Tokio 异步工作线程上随最后一个旧代际插件析构（如热更新退场），
        // 严禁同步 join() 阻塞事件循环；后台采样线程会在唤醒后自行探测 stop 并退出。
        if tokio::runtime::Handle::try_current().is_err() {
            let _ = handle.join();
        }
    }
}

#[inline]
fn global_cpu_usage() -> f32 {
    f32::from_bits(GLOBAL_CPU_BITS.load(Ordering::Relaxed))
}

/// 自适应在途状态守卫：确保在请求结束时仅释放一次并发槽位并精准统计 RTT
pub(crate) struct AdaptiveRelease {
    controller: Arc<AdaptiveController>,
    start_time: Instant,
}

impl crate::impls::ReleaseAction for AdaptiveRelease {
    fn on_release(&self) {
        let elapsed = self.start_time.elapsed();
        self.controller.release_and_record(elapsed);
    }
}

pub(crate) type AdaptiveConcurrencyGuard = crate::impls::AtomicReleaseGuard<AdaptiveRelease>;

struct AdaptiveRuntimeConfig {
    priority_header: http::header::HeaderName,
    reject_status: u16,
    reject_body: bytes::Bytes,
    retry_after_headers: ShortCircuitHeaders,
}

/// 自适应过载保护插件（Adaptive Concurrency & Load Shedding）
pub struct AdaptiveConcurrencyPlugin {
    controller: Arc<AdaptiveController>,
    runtime: AdaptiveRuntimeConfig,
    /// CPU 联动采样器租约；随插件实例生命周期自动释放。
    _cpu_sampler: Option<CpuSamplerLease>,
}

impl AdaptiveConcurrencyPlugin {
    pub fn new(config: AdaptiveConcurrencyConfig) -> anyhow::Result<Self> {
        let header_name = validate_config_fields(&config)?;
        let controller_cfg = ControllerConfig {
            min_concurrency: config.min_concurrency,
            max_concurrency: config.max_concurrency,
            initial_concurrency: config.initial_concurrency,
            sample_window_requests: config.sample_window_requests,
            min_rtt_probe_interval: Duration::from_secs(config.min_rtt_probe_interval_secs),
            min_rtt_probe_duration: Duration::from_secs(config.min_rtt_probe_duration_secs),
            headroom: config.headroom,
            cpu_threshold: config.cpu_threshold,
        };

        let controller = Arc::new(AdaptiveController::new(controller_cfg));
        let cpu_sampler = if config.cpu_threshold.is_some() {
            Some(acquire_cpu_sampler()?)
        } else {
            None
        };

        let reject_body =
            PluginAction::reject_json_bytes("Service Unavailable", &config.reject_message);
        let retry_after_headers: ShortCircuitHeaders =
            Arc::from([(RETRY_AFTER, HeaderValue::from_static("1"))]);

        Ok(Self {
            controller,
            runtime: AdaptiveRuntimeConfig {
                priority_header: header_name,
                reject_status: config.reject_status,
                reject_body,
                retry_after_headers,
            },
            _cpu_sampler: cpu_sampler,
        })
    }

    /// 获取底层控制器引用（便于测试与监控指标提取）
    pub fn controller(&self) -> &Arc<AdaptiveController> {
        &self.controller
    }
}

impl GatewayPlugin for AdaptiveConcurrencyPlugin {
    fn name(&self) -> &'static str {
        "AdaptiveConcurrency"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::LOGGING
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let rt = &self.runtime;
        self.controller.update_cpu_usage(global_cpu_usage());
        let priority = session
            .req_header()
            .headers
            .get(&rt.priority_header)
            .and_then(|v| v.to_str().ok())
            .map(RequestPriority::from_header_value)
            .unwrap_or(RequestPriority::Medium);

        if let Err(reason) = self.controller.try_acquire(priority) {
            log::debug!(
                "AdaptiveConcurrency: 请求被自适应过载保护拦截 (优先级: {:?}, 原因: {})",
                priority,
                reason
            );

            return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                status: rt.reject_status,
                body: rt.reject_body.clone(),
                headers: Some(rt.retry_after_headers.clone()),
                reason: Some(Cow::Borrowed(reason)),
            }));
        }

        ctx.set_state(AdaptiveConcurrencyGuard::new(AdaptiveRelease {
            controller: self.controller.clone(),
            start_time: Instant::now(),
        }));

        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    fn logging(&self, _session: &mut Session, ctx: &mut PluginCtx) {
        if let Some(guard) = ctx.get_state::<AdaptiveConcurrencyGuard>() {
            guard.release();
        }
    }
}

impl GatewayPluginWithConfig for AdaptiveConcurrencyPlugin {
    type Config = AdaptiveConcurrencyConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        validate_config_fields(&config)
            .map(|_| ())
            .map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    AdaptiveConcurrencyPlugin,
    galax_plugin_schema::adaptive_concurrency::META
);
