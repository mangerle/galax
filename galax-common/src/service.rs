use crate::timeout::TimeoutConfig;
use crate::upstream::UpstreamProtocol;
use serde::{Deserialize, Serialize};

/// 健康检查配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthCheckConfig {
    /// 检查类型: "tcp" | "http" | "https"
    #[serde(rename = "type")]
    pub check_type: String,
    /// HTTP/HTTPS 检查的请求路径, 默认 "/health"
    #[serde(default = "HealthCheckConfig::default_path")]
    pub path: String,
    /// 探测间隔(秒), 默认 10
    #[serde(default = "HealthCheckConfig::default_interval_secs")]
    pub interval_secs: u64,
    /// 单次探测超时(毫秒), 默认 2000
    #[serde(default = "HealthCheckConfig::default_timeout_ms")]
    pub timeout_ms: u64,
    /// 从「不健康→健康」需要的连续成功次数, 默认 2
    #[serde(default = "HealthCheckConfig::default_consecutive_success")]
    pub consecutive_success: usize,
    /// 从「健康→不健康」需要的连续失败次数, 默认 3
    #[serde(default = "HealthCheckConfig::default_consecutive_failure")]
    pub consecutive_failure: usize,
    /// 是否对所有实例并发执行探测, 默认 false
    #[serde(default)]
    pub parallel: bool,
}

impl HealthCheckConfig {
    fn default_path() -> String {
        "/health".to_string()
    }
    fn default_interval_secs() -> u64 {
        10
    }
    fn default_timeout_ms() -> u64 {
        2000
    }
    fn default_consecutive_success() -> usize {
        2
    }
    fn default_consecutive_failure() -> usize {
        3
    }
}

/// 服务级配置模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// 负载均衡策略名称。
    #[serde(default = "ServiceConfig::default_lb_policy")]
    pub lb_policy: String,
    /// 协议类型 (http / h2 / websocket)，默认 http
    #[serde(default)]
    pub protocol: UpstreamProtocol,
    /// 是否启用 TLS 传输加密，默认 false
    #[serde(default)]
    pub tls: bool,
    /// 健康检查配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckConfig>,
    /// 服务级超时与 TCP Keepalive 保活配置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
}

impl ServiceConfig {
    fn default_lb_policy() -> String {
        "round_robin".to_string()
    }
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            lb_policy: Self::default_lb_policy(),
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
        }
    }
}
