//! AdaptiveConcurrency 插件配置结构、展示元数据与纯配置校验。

use http::header::HeaderName;
use serde::Deserialize;

use crate::parse_header_name;

/// 最小并发下限默认值。
pub fn default_min_concurrency() -> usize {
    5
}

/// 最大并发上限默认值。
pub fn default_max_concurrency() -> usize {
    1000
}

/// 初始并发限制默认值。
pub fn default_initial_concurrency() -> usize {
    20
}

/// 采样窗口请求数默认值。
pub fn default_sample_window_requests() -> usize {
    100
}

/// 最小 RTT 探测间隔默认值（秒）。
pub fn default_min_rtt_probe_interval_secs() -> u64 {
    300
}

/// 探测期持续时间默认值（秒）。
pub fn default_probe_duration_secs() -> u64 {
    2
}

/// 增益步长缓冲系数默认值。
pub fn default_headroom() -> f64 {
    1.0
}

/// 优先级请求头名称默认值。
pub fn default_priority_header() -> String {
    "X-Request-Priority".to_string()
}

/// 超限拒绝状态码默认值。
pub fn default_503() -> u16 {
    503
}

/// 超限拒绝提示消息默认值。
pub fn default_reject_msg() -> String {
    "Service Unavailable: adaptive concurrency limit exceeded".to_string()
}

/// 自适应过载保护插件配置。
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
    #[serde(default = "default_probe_duration_secs")]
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

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "AdaptiveConcurrency",
    title: "自适应过载保护 (AdaptiveConcurrency)",
    description: "基于 BBR 延迟梯度与 CPU 硬件水位动态调整在途并发上限，过载时依据优先级自动丢弃次要流量保护核心业务。",
    category: "traffic",
};

/// 校验自适应并发配置字段合法性并返回解析后的优先级请求头名称。
pub fn validate_config_fields(config: &AdaptiveConcurrencyConfig) -> anyhow::Result<HeaderName> {
    if config.min_concurrency == 0 {
        anyhow::bail!("min_concurrency 必须大于 0");
    }
    if config.max_concurrency < config.min_concurrency {
        anyhow::bail!("max_concurrency 必须大于或等于 min_concurrency");
    }
    if !(config.min_concurrency..=config.max_concurrency).contains(&config.initial_concurrency) {
        anyhow::bail!(
            "initial_concurrency({}) 必须在 min_concurrency({})..=max_concurrency({}) 范围内",
            config.initial_concurrency,
            config.min_concurrency,
            config.max_concurrency
        );
    }
    if config.sample_window_requests == 0 {
        anyhow::bail!("sample_window_requests 必须大于 0");
    }
    if config.min_rtt_probe_interval_secs == 0 {
        anyhow::bail!("min_rtt_probe_interval_secs 必须大于 0");
    }
    if config.min_rtt_probe_duration_secs == 0 {
        anyhow::bail!("min_rtt_probe_duration_secs 必须大于 0");
    }
    if !config.headroom.is_finite() || config.headroom <= 0.0 {
        anyhow::bail!("headroom 必须为大于 0 的有限数");
    }
    if let Some(threshold) = config.cpu_threshold
        && (!threshold.is_finite() || !(1.0..=100.0).contains(&threshold))
    {
        anyhow::bail!("cpu_threshold 必须落在 1.0..=100.0 范围内");
    }
    if !(400..=599).contains(&config.reject_status) {
        anyhow::bail!("reject_status 必须在 400..=599 之间");
    }
    parse_header_name(
        &config.priority_header,
        "AdaptiveConcurrency priority_header",
    )
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<AdaptiveConcurrencyConfig>(args)?;
    validate_config_fields(&config).map(|_| ())
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
