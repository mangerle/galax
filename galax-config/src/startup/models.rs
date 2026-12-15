use galax_model::{DiscoveryConfig, SecretString, TimeoutConfig};
use serde::{Deserialize, Serialize};

/// 轮询型配置源调度策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollPolicyConfig {
    /// 轮询间隔（毫秒），默认 1000，允许范围 100..=3600000。
    #[serde(default = "PollPolicyConfig::default_interval_ms")]
    pub interval_ms: u64,
    /// 随机抖动上限（毫秒），默认 200，必须不大于 `interval_ms`。
    #[serde(default = "PollPolicyConfig::default_jitter_ms")]
    pub jitter_ms: u64,
}

impl PollPolicyConfig {
    /// 默认轮询间隔（毫秒）。
    pub const fn default_interval_ms() -> u64 {
        1000
    }

    /// 默认随机抖动上限（毫秒）。
    pub const fn default_jitter_ms() -> u64 {
        200
    }
}

impl Default for PollPolicyConfig {
    fn default() -> Self {
        Self {
            interval_ms: Self::default_interval_ms(),
            jitter_ms: Self::default_jitter_ms(),
        }
    }
}

/// 动态配置源的静态描述:告诉网关「去哪里拉动态配置」。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum DynamicConfigSpec {
    /// 基于本地单文件的配置源。
    File {
        /// 完整配置 YAML 的物理路径
        path: String,
    },
    /// 基于 MySQL 数据库的动态配置源。
    Mysql {
        /// sqlx 连接串,例如 "mysql://root:secret@127.0.0.1:3306/galax"
        url: String,
        /// 可选 TLS SNI 服务器名覆盖，便于代理或自定义证书域名场景开启 MySQL TLS 校验。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tls_sni_servername: Option<String>,
        /// 配置版本轮询调度策略。
        #[serde(default)]
        poll: PollPolicyConfig,
    },
    /// 基于 Nacos 配置中心的动态配置源。
    Nacos {
        /// Nacos 服务器地址,例如 "127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选
        namespace: Option<String>,
        /// 配置分组,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 配置 dataId,例如 "gateway-dynamic.yaml"
        data_id: String,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<SecretString>,
    },
    /// 基于 etcd v3 集群的动态配置源。
    Etcd {
        /// etcd 服务端地址列表，例如 `["http://127.0.0.1:2379"]`；HTTPS 端点按系统根证书校验
        endpoints: Vec<String>,
        /// 完整动态配置 YAML 对应的 key，例如 `/galax/dynamic-config`
        key: String,
        /// 认证用户名，可选；与 password 必须成对配置
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// 认证密码，可选
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<SecretString>,
    },
}

impl std::fmt::Debug for DynamicConfigSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { path } => f.debug_struct("File").field("path", path).finish(),
            Self::Mysql {
                url,
                tls_sni_servername,
                poll,
            } => f
                .debug_struct("Mysql")
                .field("url", &galax_model::secret::mask_mysql_url(url))
                .field("tls_sni_servername", tls_sni_servername)
                .field("poll", poll)
                .finish(),
            Self::Nacos {
                server_addr,
                namespace,
                group,
                data_id,
                username,
                password: _,
            } => f
                .debug_struct("Nacos")
                .field("server_addr", server_addr)
                .field("namespace", namespace)
                .field("group", group)
                .field("data_id", data_id)
                .field("username", username)
                .field("password", &"******")
                .finish(),
            Self::Etcd {
                endpoints,
                key,
                username,
                password: _,
            } => f
                .debug_struct("Etcd")
                .field("endpoints", endpoints)
                .field("key", key)
                .field("username", username)
                .field("password", &"******")
                .finish(),
        }
    }
}

/// 日志输出格式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Full,
    Compact,
    Pretty,
    Json,
}

/// 终端输出目标。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleTarget {
    #[default]
    Stdout,
    Stderr,
}

/// 终端日志配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub target: ConsoleTarget,
}

/// ANSI 颜色模式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AnsiMode {
    #[default]
    Auto,
    Always,
    Never,
}

/// 文件日志轮转策略。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogRotation {
    Never,
    Hourly,
    #[default]
    Daily,
}

/// 文件日志配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileLogConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "FileLogConfig::default_path")]
    pub path: String,
    #[serde(default)]
    pub rotation: LogRotation,
    #[serde(default = "FileLogConfig::default_max_files")]
    pub max_files: usize,
}

impl FileLogConfig {
    pub fn default_path() -> String {
        "logs/galax.log".to_string()
    }

    pub fn default_max_files() -> usize {
        10
    }
}

impl Default for FileLogConfig {
    fn default() -> Self {
        FileLogConfig {
            enabled: true,
            path: Self::default_path(),
            rotation: LogRotation::default(),
            max_files: Self::default_max_files(),
        }
    }
}

/// 时间戳配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimestampConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub(crate) fn default_true() -> bool {
    true
}

impl Default for TimestampConfig {
    fn default() -> Self {
        TimestampConfig { enabled: true }
    }
}

/// 访问日志（Access Log）输出格式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccessLogFormat {
    #[default]
    Text,
    Json,
}

/// 访问日志中的 Query 参数记录策略。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccessLogQueryPolicy {
    /// 原样记录完整 Query，仅适合确认无敏感参数的受控环境。
    Full,
    /// 保留 Query 结构并对敏感键值脱敏。
    #[default]
    Redacted,
    /// 只记录路径，不记录 Query。
    None,
}

/// 访问日志（Access Log）配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessLogConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub format: AccessLogFormat,
    #[serde(default = "AccessLogConfig::default_path")]
    pub path: String,
    #[serde(default)]
    pub console: bool,
    /// Query 参数记录策略，默认对敏感字段脱敏。
    #[serde(default)]
    pub query: AccessLogQueryPolicy,
}

impl AccessLogConfig {
    pub fn default_path() -> String {
        "logs/access.log".to_string()
    }
}

impl Default for AccessLogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            format: AccessLogFormat::default(),
            path: Self::default_path(),
            console: false,
            query: AccessLogQueryPolicy::default(),
        }
    }
}

/// 日志子系统配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default)]
    pub file: FileLogConfig,
    #[serde(default)]
    pub console: ConsoleConfig,
    #[serde(default)]
    pub timestamp: TimestampConfig,
    #[serde(default = "default_true")]
    pub show_target: bool,
    #[serde(default)]
    pub show_thread: bool,
    #[serde(default)]
    pub ansi: AnsiMode,
    #[serde(default)]
    pub access_log: AccessLogConfig,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: None,
            format: LogFormat::default(),
            file: FileLogConfig::default(),
            console: ConsoleConfig::default(),
            timestamp: TimestampConfig::default(),
            show_target: true,
            show_thread: false,
            ansi: AnsiMode::default(),
            access_log: AccessLogConfig::default(),
        }
    }
}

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

/// 管理端数据库配置（独立于动态配置中心数据库）。
///
/// 仅管理端进程使用，保存用户账号、审计日志、共享登录限流与节点注册数据；
/// 网关数据面与配置中心均不访问该连接。
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminDatabaseConfig {
    /// 管理端 MySQL 连接串（建议独立 schema 与独立账号），例如
    /// `mysql://galax_console:secret@127.0.0.1:3306/galax_console`
    pub url: String,
    /// 可选 TLS SNI 服务器名覆盖
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_sni_servername: Option<String>,
}

impl std::fmt::Debug for AdminDatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminDatabaseConfig")
            .field("url", &galax_model::secret::mask_mysql_url(&self.url))
            .field("tls_sni_servername", &self.tls_sni_servername)
            .finish()
    }
}

/// 数据面节点向独立管理端注册心跳所需的配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRegistrationConfig {
    /// 管理端地址；配置后节点周期上报注册心跳（例如 `http://console-host:9001`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 节点内部接口与心跳共享令牌；配置 `url` 时必填
    #[serde(default)]
    pub token: SecretString,
}

/// 独立管理端服务端配置（与数据面网关配置完全分离）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleAdminConfig {
    #[serde(default = "ConsoleAdminConfig::default_port")]
    pub port: u16,
    #[serde(default)]
    pub jwt_secret: SecretString,
    #[serde(default)]
    pub tls_cert: Option<String>,
    #[serde(default)]
    pub tls_key: Option<String>,
    /// 管理端独立数据库配置（必填）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<AdminDatabaseConfig>,
    /// 节点内部接口与心跳共享令牌（必填）
    #[serde(default)]
    pub token: SecretString,
}

impl ConsoleAdminConfig {
    /// 管理端默认监听端口。
    pub fn default_port() -> u16 {
        9001
    }
}

impl Default for ConsoleAdminConfig {
    fn default() -> Self {
        Self {
            port: Self::default_port(),
            jwt_secret: SecretString::default(),
            tls_cert: None,
            tls_key: None,
            database: None,
            token: SecretString::default(),
        }
    }
}

/// 独立管理端进程启动配置。
///
/// 管理端只需要动态配置源、日志配置与管理端服务配置，不包含数据面监听端口或
/// Pingora 配置；通过独立二进制 `galax-console -c console.yaml` 加载。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleServerConfig {
    pub dynamic_config: DynamicConfigSpec,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub console: ConsoleAdminConfig,
}

/// 明文 HTTP 监听配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "HttpConfig::default_port")]
    pub port: u16,
}

impl HttpConfig {
    pub fn default_port() -> u16 {
        8000
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            enabled: true,
            port: Self::default_port(),
        }
    }
}

/// 下游 TLS 终止配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "TlsConfig::default_port")]
    pub port: u16,
    #[serde(default)]
    pub cert: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub enable_h2: bool,
}

impl TlsConfig {
    pub fn default_port() -> u16 {
        8443
    }
}

impl Default for TlsConfig {
    fn default() -> Self {
        TlsConfig {
            enabled: false,
            port: Self::default_port(),
            cert: String::new(),
            key: String::new(),
            enable_h2: false,
        }
    }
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
