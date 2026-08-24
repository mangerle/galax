pub mod controller;
#[cfg(test)]
mod tests;

pub use controller::{AdaptiveController, ControllerConfig, RequestPriority};

use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
        if !self.released.swap(true, Ordering::SeqCst) {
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

/// 自适应过载保护插件（Adaptive Concurrency & Load Shedding）
pub struct AdaptiveConcurrencyPlugin {
    controller: Arc<AdaptiveController>,
    priority_header: http::header::HeaderName,
    reject_status: u16,
    reject_body: bytes::Bytes,
}

impl AdaptiveConcurrencyPlugin {
    pub fn new(config: AdaptiveConcurrencyConfig) -> anyhow::Result<Self> {
        if config.min_concurrency == 0 {
            anyhow::bail!("min_concurrency 必须大于 0");
        }
        if config.max_concurrency < config.min_concurrency {
            anyhow::bail!("max_concurrency 必须大于或等于 min_concurrency");
        }
        if !(400..=599).contains(&config.reject_status) {
            anyhow::bail!("reject_status 必须在 400..=599 之间");
        }

        let header_name = http::header::HeaderName::from_str(&config.priority_header)?;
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

        // 若配置了 CPU 水位监控，拉起后台异步任务周期性采集 CPU 使用率
        if config.cpu_threshold.is_some() {
            let weak_ctrl = Arc::downgrade(&controller);
            tokio::spawn(async move {
                let mut sys = sysinfo::System::new();
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let Some(ctrl) = weak_ctrl.upgrade() else {
                        // 插件实例已被释放（如热重载），优雅终止后台采样任务
                        break;
                    };
                    sys.refresh_cpu_usage();
                    let global_cpu = sys.global_cpu_usage();
                    ctrl.update_cpu_usage(global_cpu);
                }
            });
        }

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });

        Ok(Self {
            controller,
            priority_header: header_name,
            reject_status: config.reject_status,
            reject_body: bytes::Bytes::from(reject_json.to_string()),
        })
    }

    /// 获取底层控制器引用（便于测试与监控指标提取）
    pub fn controller(&self) -> &Arc<AdaptiveController> {
        &self.controller
    }
}

#[async_trait]
impl GatewayPlugin for AdaptiveConcurrencyPlugin {
    fn name(&self) -> &str {
        "AdaptiveConcurrency"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        // 从请求头提取优先级
        let priority = session
            .req_header()
            .headers
            .get(&self.priority_header)
            .and_then(|v| v.to_str().ok())
            .map(RequestPriority::from_header_value)
            .unwrap_or(RequestPriority::Medium);

        // 尝试获取自适应并发槽位
        if let Err(reason) = self.controller.try_acquire(priority) {
            log::warn!(
                "AdaptiveConcurrency: 请求被自适应过载保护拦截 (优先级: {:?}, 原因: {})",
                priority,
                reason
            );

            let mut headers = HashMap::new();
            headers.insert("Retry-After".to_string(), "1".to_string());

            return Ok(PluginAction::ShortCircuit {
                status: self.reject_status,
                body: self.reject_body.clone(),
                headers: Some(headers),
                reason: Some(reason.to_string()),
            });
        }

        // 成功占用槽位，注入守卫以记录 RTT 与并发回收
        ctx.set_state(AdaptiveConcurrencyGuard::new(self.controller.clone()));

        Ok(PluginAction::Continue)
    }

    async fn logging(&self, _session: &mut Session, ctx: &mut GatewayCtx) {
        if let Some(guard) = ctx.get_state::<AdaptiveConcurrencyGuard>() {
            guard.release();
        }
    }
}

impl GatewayPluginWithConfig for AdaptiveConcurrencyPlugin {
    type Config = AdaptiveConcurrencyConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AdaptiveConcurrencyPlugin>::new("AdaptiveConcurrency") as &'static dyn PluginCreator
}
