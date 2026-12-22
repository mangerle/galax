//! 启动配置模型按职责域拆分的公开入口。

use galax_model::{DiscoveryConfig, RedisConfig, TimeoutConfig, TracingConfig};
use serde::{Deserialize, Serialize};

mod console;
mod dynamic_source;
mod network;
mod observability;

pub use console::{
    AdminDatabaseConfig, ConsoleAdminConfig, ConsoleServerConfig, NodeRegistrationConfig,
};
pub use dynamic_source::{DynamicConfigSpec, PollPolicyConfig};
pub use galax_model::logging::{
    AccessLogConfig, AccessLogFormat, AccessLogQueryPolicy, AnsiMode, ConsoleConfig, ConsoleTarget,
    FileLogConfig, LogConfig, LogFormat, LogRotation, TimestampConfig,
};
pub use network::{HttpConfig, L4ListenerConfig, TlsConfig};
pub use observability::ObservabilityConfig;

/// 网关启动配置。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub tls: TlsConfig,
    /// 原生 L4 TCP / TLS SNI 透传监听端口列表（端口内 SNI 路由与后端通过动态配置热更新）。
    #[serde(default)]
    pub l4_listeners: Vec<L4ListenerConfig>,
    /// 已废弃的启动期服务发现兼容字段。
    ///
    /// 新配置应使用动态配置中的 `discovery_sources`。该字段仅在动态配置尚无发现源时
    /// 作为一次性迁移种子写入，之后由配置仓库成为唯一事实来源。
    #[serde(default)]
    pub discovery: Vec<DiscoveryConfig>,
    #[serde(default)]
    pub dynamic_route: bool,
    /// 动态兜底路由的服务列表兜底轮询间隔（秒），默认 1 秒，允许范围 1..=3600。
    ///
    /// Nacos SDK 未提供服务列表级推送订阅，服务级增删只能依赖兜底轮询发现。缩短间隔
    /// 可把新服务兜底路由生效延迟从 30 秒级降到秒级，但会按比例增加 `get_services`
    /// 调用频率；服务总数特别大（需要大量分页）时可调大该值。
    #[serde(default = "GatewayConfig::default_dynamic_route_poll_interval_secs")]
    pub dynamic_route_poll_interval_secs: u64,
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
    pub tracing: TracingConfig,
    /// 可选 Redis 分布式协同后端（支持单机与集群、拓扑刷新与连接池）。
    #[serde(default)]
    pub redis: RedisConfig,
    #[serde(default)]
    pub console: NodeRegistrationConfig,
}

impl GatewayConfig {
    pub(crate) fn default_background_threads() -> usize {
        1
    }

    /// 动态兜底路由兜底轮询默认间隔（秒）。
    pub(crate) const fn default_dynamic_route_poll_interval_secs() -> u64 {
        1
    }
}
