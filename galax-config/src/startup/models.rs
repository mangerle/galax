use galax_model::{DiscoveryConfig, SecretString, TimeoutConfig};
use serde::{Deserialize, Serialize};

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
            } => f
                .debug_struct("Mysql")
                .field("url", &galax_model::secret::mask_mysql_url(url))
                .field("tls_sni_servername", tls_sni_servername)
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
/// 仅控制台进程使用，保存用户账号、审计日志、共享登录限流与节点注册数据；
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

/// 网关节点静态身份与内部通信配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// 节点唯一标识；留空时按主机名与业务端口自动生成
    #[serde(default)]
    pub id: String,
    /// 节点只读运行态接口外部可达地址，例如 `http://10.0.0.8:9000`；
    /// 留空时默认 `http://127.0.0.1:{observability.port}`
    #[serde(default)]
    pub api_url: String,
    /// 独立部署控制台的地址；配置后节点会周期性向该控制台发送注册心跳
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_url: Option<String>,
    /// 节点内部接口与注册心跳共享的鉴权令牌（独立部署时必填）
    #[serde(default)]
    pub token: SecretString,
}

impl NodeConfig {
    /// 返回生效的节点标识；未显式配置时使用 `主机名-业务端口` 兜底。
    pub fn effective_id(&self, config: &GatewayConfig) -> String {
        let explicit = self.id.trim();
        if !explicit.is_empty() {
            return explicit.to_string();
        }
        let host = std::env::var("HOSTNAME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "galax".to_string());
        let port = if config.http.enabled {
            config.http.port
        } else if config.tls.enabled {
            config.tls.port
        } else {
            config.console.port
        };
        format!("{host}-{port}")
    }

    /// 返回生效的节点只读接口地址；未显式配置时回退本机可观测性端口。
    pub fn effective_api_url(&self, config: &GatewayConfig) -> String {
        let explicit = self.api_url.trim().trim_end_matches('/');
        if !explicit.is_empty() {
            return explicit.to_string();
        }
        format!("http://127.0.0.1:{}", config.observability.port)
    }
}

/// 控制台管理服务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConsoleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "AdminConsoleConfig::default_port")]
    pub port: u16,
    #[serde(default)]
    pub jwt_secret: SecretString,
    #[serde(default)]
    pub tls_cert: Option<String>,
    #[serde(default)]
    pub tls_key: Option<String>,
    /// 是否以独立控制台进程运行（不启动数据面代理监听）
    #[serde(default)]
    pub standalone: bool,
    /// 管理端独立数据库配置；console.enabled=true 时必填
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<AdminDatabaseConfig>,
}

impl AdminConsoleConfig {
    pub fn default_port() -> u16 {
        9001
    }
}

impl Default for AdminConsoleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: Self::default_port(),
            jwt_secret: SecretString::default(),
            tls_cert: None,
            tls_key: None,
            standalone: false,
            database: None,
        }
    }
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
    /// 作为一次性迁移种子写入，之后由 ConfigStore 成为唯一事实来源。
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
    pub console: AdminConsoleConfig,
    /// 节点身份、运行态查询地址与独立控制台注册配置
    #[serde(default)]
    pub node: NodeConfig,
}

impl GatewayConfig {
    pub(crate) fn default_background_threads() -> usize {
        1
    }
}
