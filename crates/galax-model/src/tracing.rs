//! 分布式链路追踪配置模型（W3C `traceparent` 上下文透传 + 轻量 OTLP/HTTP 采样上报）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// 分布式链路追踪启动配置（位于 `gateway.yaml` 的 `tracing` 段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracingConfig {
    /// 是否启用 W3C `traceparent` 链路追踪（默认 `false`，关闭时数据面零额外开销）。
    #[serde(default)]
    pub enabled: bool,
    /// 上报到 OTLP 后端的服务名称（默认 `"galax-gateway"`）。
    #[serde(default = "TracingConfig::default_service_name")]
    pub service_name: String,
    /// 头部采样比例（`0.0..=1.0`，默认 `0.1`）；上游已携带 `traceparent` 时优先遵循其 sampled 位。
    #[serde(default = "TracingConfig::default_sample_ratio")]
    pub sample_ratio: f64,
    /// 可选 OTLP/HTTP JSON 接收端点（如 `"http://127.0.0.1:4318/v1/traces"`）；
    /// 未配置时仅执行 W3C `traceparent`/`tracestate` 透传与访问日志关联，不发起外部网络上报。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otlp_endpoint: Option<String>,
    /// 上报 OTLP 端点时附带的自定义请求头（如鉴权 Header）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub otlp_headers: HashMap<String, String>,
    /// 单次批量上报的最大 Span 数量（默认 `128`，范围 `1..=4096`）。
    #[serde(default = "TracingConfig::default_export_batch_size")]
    pub export_batch_size: usize,
    /// 后台批量上报最大等待间隔（毫秒，默认 `5000`，范围 `100..=60000`）。
    #[serde(default = "TracingConfig::default_export_interval_ms")]
    pub export_interval_ms: u64,
    /// 有界内存队列容量上限（默认 `2048`，范围 `64..=65536`；队列满时丢弃新 Span，绝不阻塞数据面）。
    #[serde(default = "TracingConfig::default_max_queue_size")]
    pub max_queue_size: usize,
}

impl Default for TracingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            service_name: Self::default_service_name(),
            sample_ratio: Self::default_sample_ratio(),
            otlp_endpoint: None,
            otlp_headers: HashMap::new(),
            export_batch_size: Self::default_export_batch_size(),
            export_interval_ms: Self::default_export_interval_ms(),
            max_queue_size: Self::default_max_queue_size(),
        }
    }
}

impl TracingConfig {
    fn default_service_name() -> String {
        "galax-gateway".to_string()
    }

    const fn default_sample_ratio() -> f64 {
        0.1
    }

    const fn default_export_batch_size() -> usize {
        128
    }

    const fn default_export_interval_ms() -> u64 {
        5000
    }

    const fn default_max_queue_size() -> usize {
        2048
    }

    /// 校验分布式链路追踪配置的合法范围。
    ///
    /// # Errors
    /// 当采样率、服务名、OTLP 端点或队列参数非法时返回中文错误描述。
    pub fn validate(&self) -> Result<(), String> {
        if self.service_name.trim().is_empty() {
            return Err("tracing.service_name 不能为空".to_string());
        }
        if !self.sample_ratio.is_finite() || !(0.0..=1.0).contains(&self.sample_ratio) {
            return Err(format!(
                "tracing.sample_ratio ({}) 必须在 0.0..=1.0 范围内",
                self.sample_ratio
            ));
        }
        if let Some(ref endpoint) = self.otlp_endpoint {
            let trimmed = endpoint.trim();
            if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
                return Err(format!(
                    "tracing.otlp_endpoint [{}] 必须以 http:// 或 https:// 开头",
                    endpoint
                ));
            }
        }
        if !(1..=4096).contains(&self.export_batch_size) {
            return Err(format!(
                "tracing.export_batch_size ({}) 必须在 1..=4096 范围内",
                self.export_batch_size
            ));
        }
        if !(100..=60_000).contains(&self.export_interval_ms) {
            return Err(format!(
                "tracing.export_interval_ms ({}) 必须在 100..=60000 范围内",
                self.export_interval_ms
            ));
        }
        if !(64..=65_536).contains(&self.max_queue_size) {
            return Err(format!(
                "tracing.max_queue_size ({}) 必须在 64..=65536 范围内",
                self.max_queue_size
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tracing_config_is_disabled_and_valid() {
        let cfg = TracingConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn invalid_tracing_config_values_are_rejected() {
        let bad_ratio = TracingConfig {
            sample_ratio: 1.5,
            ..Default::default()
        };
        assert!(bad_ratio.validate().is_err());

        let bad_endpoint = TracingConfig {
            otlp_endpoint: Some("grpc://127.0.0.1:4317".to_string()),
            ..Default::default()
        };
        assert!(bad_endpoint.validate().is_err());
    }
}
