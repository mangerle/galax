//! galax-config:网关配置语义层。
//!
//! 统一承载启动配置([`startup`])、动态配置模型([`dynamic`])、
//! 配置仓库抽象与实现([`store`])。数据面(gateway)与未来的控制面(console)
//! 都通过此处的抽象访问配置,屏蔽底层是文件还是配置中心的差异。
//!
//! ## 命名说明
//!
//! 动态配置类型命名为 [`DynamicConfig`] 而非 `DynamicSnapshot`——本类型表达的是
//! 「要应用的配置内容」,而非「某一时刻系统状态的副本」。命名刻意区别于
//! snapshot,以免与监控系统中的「状态快照」概念混淆。

pub mod dynamic;
pub mod startup;
pub mod store;

pub use dynamic::parse_dynamic_config;

pub use startup::{
    AccessLogConfig, AccessLogFormat, AccessLogQueryPolicy, AdminDatabaseConfig, AnsiMode,
    ConsoleAdminConfig, ConsoleConfig, ConsoleServerConfig, ConsoleTarget, DynamicConfigSpec,
    FileLogConfig, GatewayConfig, HttpConfig, LogConfig, LogFormat, LogRotation,
    NodeRegistrationConfig, ObservabilityConfig, PollPolicyConfig, TimestampConfig, TlsConfig,
};
pub use store::EtcdConfigStore;
pub use store::MysqlConfigStore;
pub use store::NacosConfigStore;
pub use store::{
    CachedConfigStore, ChangeEmitter, ChangeMask, ChangeSubscription, ConfigBackend, ConfigChange,
    ConfigChangeSource, ConfigModify, ConfigNotification, ConfigRevision, ConfigRuntime,
    ConfigStoreHandle, ConfigStoreResult, ConfigView, DiscoveryDiff, PollPolicy, PollingSource,
    RevisionedBackend, StoreError, VersionedConfig, diff_configs, map_validation_error,
    validate_dynamic_config,
};
pub use store::{FileChangeSource, FileConfigStore};
