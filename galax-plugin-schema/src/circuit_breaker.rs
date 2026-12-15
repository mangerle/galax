//! CircuitBreaker 插件配置类型、展示元数据与纯配置校验模块。

use std::time::Duration;

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// CircuitBreaker 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "CircuitBreaker",
    title: "熔断降级 (CircuitBreaker)",
    description: "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
    category: "security",
};

/// 熔断器配置参数。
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

/// 熔断器插件配置。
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

/// 解析熔断器配置并补齐默认参数，同时完成语义合法性校验。
///
/// # Errors
/// 阈值越界、窗口/最小调用数关系非法、半开恢复阈值或降级状态码非法时返回中文错误。
pub fn parse_circuit_breaker_params(
    config: &CircuitBreakerConfig,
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
    let fallback_body = config.fallback_body.clone().unwrap_or_else(|| {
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

/// 校验熔断器插件配置语义合法性。
///
/// # Errors
/// 配置字段非法时返回中文错误，具体规则见 [`parse_circuit_breaker_params`]。
pub fn validate_circuit_breaker_config(config: &CircuitBreakerConfig) -> anyhow::Result<()> {
    parse_circuit_breaker_params(config).map(|_| ())
}

/// 从 JSON 参数解析并校验 CircuitBreaker 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: CircuitBreakerConfig = parse_plugin_config(META.name, args)?;
    validate_circuit_breaker_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
