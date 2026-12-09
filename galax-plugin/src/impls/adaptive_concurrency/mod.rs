pub mod controller;
#[cfg(test)]
mod tests;

pub use controller::{AdaptiveController, ControllerConfig, RequestPriority};

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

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
    let mut sys = sysinfo::System::new();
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
        let _ = handle.join();
        GLOBAL_CPU_BITS.store(0, Ordering::Relaxed);
    }
}

#[inline]
fn global_cpu_usage() -> f32 {
    f32::from_bits(GLOBAL_CPU_BITS.load(Ordering::Relaxed))
}

fn default_min_concurrency() -> usize {
    5
}

fn default_max_concurrency() -> usize {
    1000
}

fn default_initial_concurrency() -> usize {
    20
}

fn default_sample_window_requests() -> usize {
    100
}

fn default_min_rtt_probe_interval_secs() -> u64 {
    300
}

fn default_headroom() -> f64 {
    1.0
}

fn default_503() -> u16 {
    503
}

fn default_reject_msg() -> String {
    "Service Unavailable: adaptive concurrency limit exceeded".to_string()
}

fn default_priority_header() -> String {
    "X-Request-Priority".to_string()
}

/// 自适应过载保护插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct AdaptiveConcurrencyConfig {
    /// 最小并发下限，防止过度缩容（默认 5）
    #[serde(default = "default_min_concurrency")]
    pub min_concurrency: usize,

    /// 最大并发上限（默认 1000）
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: usize,

    /// 初始并发限制（默认 20）
    #[serde(default = "default_initial_concurrency")]
    pub initial_concurrency: usize,

    /// 重新计算梯度的采样请求窗口大小（默认 100）
    #[serde(default = "default_sample_window_requests")]
    pub sample_window_requests: usize,

    /// 最小 RTT 周期性探测间隔（秒，默认 300）
    #[serde(default = "default_min_rtt_probe_interval_secs")]
    pub min_rtt_probe_interval_secs: u64,

    /// 探测期持续时间（秒，默认 2）
    #[serde(default = "crate::impls::adaptive_concurrency::default_probe_duration_secs")]
    pub min_rtt_probe_duration_secs: u64,

    /// 增益步长缓冲系数（默认 1.0）
    #[serde(default = "default_headroom")]
    pub headroom: f64,

    /// CPU 过载警戒水位百分比（如 85.0，None 表示不启用 CPU 联动检测）
    #[serde(default)]
    pub cpu_threshold: Option<f32>,

    /// 优先级请求头名称（默认 "X-Request-Priority"）
    #[serde(default = "default_priority_header")]
    pub priority_header: String,

    /// 超限拒绝状态码（默认 503）
    #[serde(default = "default_503")]
    pub reject_status: u16,

    /// 超限拒绝提示消息
    #[serde(default = "default_reject_msg")]
    pub reject_message: String,
}

pub(crate) fn default_probe_duration_secs() -> u64 {
    2
}

/// 自适应在途状态守卫：确保在请求结束时仅释放一次并发槽位并精准统计 RTT
struct AdaptiveConcurrencyGuard {
    controller: Arc<AdaptiveController>,
    start_time: Instant,
    released: AtomicBool,
}

impl AdaptiveConcurrencyGuard {
    fn new(controller: Arc<AdaptiveController>) -> Self {
        Self {
            controller,
            start_time: Instant::now(),
            released: AtomicBool::new(false),
        }
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            let elapsed = self.start_time.elapsed();
            self.controller.release_and_record(elapsed);
        }
    }
}

impl Drop for AdaptiveConcurrencyGuard {
    fn drop(&mut self) {
        self.release();
    }
}

struct AdaptiveRuntimeConfig {
    priority_header: http::header::HeaderName,
    reject_status: u16,
    reject_body: bytes::Bytes,
}

/// 自适应过载保护插件（Adaptive Concurrency & Load Shedding）
pub struct AdaptiveConcurrencyPlugin {
    controller: Arc<AdaptiveController>,
    runtime: arc_swap::ArcSwap<AdaptiveRuntimeConfig>,
    /// CPU 联动采样器租约；配置关闭 CPU 阈值时主动释放。
    cpu_sampler: parking_lot::Mutex<Option<CpuSamplerLease>>,
}

fn validate_config_fields(
    config: &AdaptiveConcurrencyConfig,
) -> anyhow::Result<http::header::HeaderName> {
    if config.min_concurrency == 0 {
        anyhow::bail!("min_concurrency 必须大于 0");
    }
    if config.max_concurrency < config.min_concurrency {
        anyhow::bail!("max_concurrency 必须大于或等于 min_concurrency");
    }
    if !(400..=599).contains(&config.reject_status) {
        anyhow::bail!("reject_status 必须在 400..=599 之间");
    }
    Ok(http::header::HeaderName::from_str(&config.priority_header)?)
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

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });

        Ok(Self {
            controller,
            runtime: arc_swap::ArcSwap::new(Arc::new(AdaptiveRuntimeConfig {
                priority_header: header_name,
                reject_status: config.reject_status,
                reject_body: bytes::Bytes::from(reject_json.to_string()),
            })),
            cpu_sampler: parking_lot::Mutex::new(cpu_sampler),
        })
    }

    /// 获取底层控制器引用（便于测试与监控指标提取）
    pub fn controller(&self) -> &Arc<AdaptiveController> {
        &self.controller
    }
}

impl GatewayPlugin for AdaptiveConcurrencyPlugin {
    fn name(&self) -> &str {
        "AdaptiveConcurrency"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::LOGGING
    }

    fn try_reconfigure(&self, args: Option<&serde_json::Value>) -> crate::PluginResult<bool> {
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        let config: AdaptiveConcurrencyConfig = serde_json::from_value(val)?;
        let header_name = validate_config_fields(&config)?;
        let mut sampler = self.cpu_sampler.lock();
        if config.cpu_threshold.is_some() && sampler.is_none() {
            *sampler = Some(acquire_cpu_sampler()?);
        } else if config.cpu_threshold.is_none() {
            *sampler = None;
        }
        drop(sampler);
        self.controller.reconfigure(ControllerConfig {
            min_concurrency: config.min_concurrency,
            max_concurrency: config.max_concurrency,
            initial_concurrency: config.initial_concurrency,
            sample_window_requests: config.sample_window_requests,
            min_rtt_probe_interval: Duration::from_secs(config.min_rtt_probe_interval_secs),
            min_rtt_probe_duration: Duration::from_secs(config.min_rtt_probe_duration_secs),
            headroom: config.headroom,
            cpu_threshold: config.cpu_threshold,
        });
        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });
        self.runtime.store(Arc::new(AdaptiveRuntimeConfig {
            priority_header: header_name,
            reject_status: config.reject_status,
            reject_body: bytes::Bytes::from(reject_json.to_string()),
        }));
        Ok(true)
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let rt = self.runtime.load();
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

            let headers = vec![("Retry-After".to_string(), "1".to_string())];

            return HookOutput::Ready(Ok(PluginAction::ShortCircuit {
                status: rt.reject_status,
                body: rt.reject_body.clone(),
                headers: Some(headers),
                reason: Some(reason.to_string()),
            }));
        }

        ctx.set_state(AdaptiveConcurrencyGuard::new(self.controller.clone()));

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
    "AdaptiveConcurrency",
    "自适应过载保护 (AdaptiveConcurrency)",
    "基于 BBR 延迟梯度与 CPU 硬件水位动态调整在途并发上限，过载时依据优先级自动丢弃次要流量保护核心业务。",
    "traffic"
);
