//! 可观测性配置模型。

use serde::{Deserialize, Serialize};

/// 可观测性配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilityConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "ObservabilityConfig::default_port")]
    pub port: u16,
    #[serde(default = "ObservabilityConfig::default_metrics_path")]
    pub metrics_path: String,
    #[serde(default = "ObservabilityConfig::default_live_path")]
    pub live_path: String,
    #[serde(default = "ObservabilityConfig::default_ready_path")]
    pub ready_path: String,
    #[serde(default = "ObservabilityConfig::default_health_path")]
    pub health_path: String,
}

impl ObservabilityConfig {
    pub fn default_port() -> u16 {
        9000
    }

    pub fn default_metrics_path() -> String {
        "/metrics".to_string()
    }

    pub fn default_live_path() -> String {
        "/live".to_string()
    }

    pub fn default_ready_path() -> String {
        "/ready".to_string()
    }

    pub fn default_health_path() -> String {
        "/health".to_string()
    }
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        ObservabilityConfig {
            enabled: false,
            port: Self::default_port(),
            metrics_path: Self::default_metrics_path(),
            live_path: Self::default_live_path(),
            ready_path: Self::default_ready_path(),
            health_path: Self::default_health_path(),
        }
    }
}
