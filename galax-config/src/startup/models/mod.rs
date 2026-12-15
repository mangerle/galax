//! 启动配置模型按职责域拆分的公开入口。

use galax_model::{DiscoveryConfig, TimeoutConfig};
use serde::{Deserialize, Serialize};

mod console;
mod dynamic_source;
mod logging;
mod network;
mod observability;

pub use console::{
    AdminDatabaseConfig, ConsoleAdminConfig, ConsoleServerConfig, NodeRegistrationConfig,
};
pub use dynamic_source::{DynamicConfigSpec, PollPolicyConfig};
pub use logging::{
    AccessLogConfig, AccessLogFormat, AccessLogQueryPolicy, AnsiMode, ConsoleConfig, ConsoleTarget,
    FileLogConfig, LogConfig, LogFormat, LogRotation, TimestampConfig,
};
pub use network::{HttpConfig, TlsConfig};
pub use observability::ObservabilityConfig;

/// 反序列化默认值辅助：返回布尔真值。
pub(crate) fn default_true() -> bool {
    true
}

/// 网关启动配置。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub tls: TlsConfig,
    /// 已废弃的启动期服务发现兼容字段。
    ///
    /// 新配置应使用动态配置中的 `discovery_sources`。该字段仅在动态配置尚无发现源时
    /// 作为一次性迁移种子写入，之后由配置仓库成为唯一事实来源。
    #[serde(default)]
    pub discovery: Vec<DiscoveryConfig>,
    #[serde(default)]
    pub dynamic_route: bool,
    #[serde(default = "GatewayConfig::default_background_threads")]
    pub background_threads: usize,
    pub dynamic_config: DynamicConfigSpec,
    /// Pingora 底层服务配置段，保留为通用 YAML 值，由二进制入口 `galax` 解析为 `ServerConf`，
    /// 避免配置库反向依赖 Pingora 运行时。
    pub pingora: Option<yaml_serde::Value>,
    #[serde(default)]
    pub timeout: TimeoutConfig,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub console: NodeRegistrationConfig,
}

impl GatewayConfig {
    pub(crate) fn default_background_threads() -> usize {
        1
    }
}
