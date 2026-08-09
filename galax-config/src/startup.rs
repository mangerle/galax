use std::fs::File;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use galax_common::{DiscoveryConfig, TimeoutConfig};

/// 动态配置源的静态描述:告诉网关「去哪里拉动态配置」。
///
/// 网关启动时根据此字段选择并构造对应的 [`ConfigStore`](crate::store::ConfigStore) 实现。
/// 支持本地文件(`File`)与 Nacos 配置中心(`Nacos`)两种分支,
/// 由 `DynamicConfigSpec::build`(实现见 [`store`](crate::store) 模块)内部转译为具体实现;
/// 后续可平滑扩展 `Etcd` 等。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DynamicConfigSpec {
    /// 基于本地单文件的配置源。整份 YAML 直接对应 [`crate::dynamic::DynamicConfig`],
    /// 修改保存后网关会在 300ms 内自动热重载。
    File {
        /// 完整配置 YAML 的物理路径
        path: String,
    },
    /// 基于 MySQL 数据库的动态配置源(兼容 MySQL 5.7,见设计文档 §7)。
    ///
    /// 每个配置实体(路由/插件/服务/证书/域名/MCP 服务)独占一行,行级 CRUD 写入,
    /// 事务提交后即时广播细粒度变更事件。表结构需手动执行 `docs/sql/mysql.sql`
    /// 初始化,网关启动时校验种子行,缺失即 fail-fast。
    Mysql {
        /// sqlx 连接串,例如 "mysql://root:secret@127.0.0.1:3306/galax"
        url: String,
    },
    /// 基于 Nacos 配置中心的动态配置源。一个 `data_id` 对应一份完整
    /// [`DynamicConfig`](crate::dynamic::DynamicConfig) YAML 字符串,
    /// 在 Nacos 控制台修改后经长连接实时推送热重载。
    Nacos {
        /// Nacos 服务器地址,例如 "127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选;"" 或 None 代表 public 命名空间
        namespace: Option<String>,
        /// 配置分组,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 配置 dataId,例如 "gateway-dynamic.yaml"
        data_id: String,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<String>,
    },
}

/// 手写 Debug:Mysql 分支的 `url`(连接串含密码)经 [`mask_mysql_url`] 遮盖、
/// Nacos 分支的 `password` 输出 `******`,避免配置源凭据进日志(最小披露原则)。
/// `GatewayConfig` 的 derive(Debug) 经字段级委托自动继承此脱敏。
impl std::fmt::Debug for DynamicConfigSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { path } => f.debug_struct("File").field("path", path).finish(),
            Self::Mysql { url } => f
                .debug_struct("Mysql")
                .field("url", &crate::store::mysql::mask_mysql_url(url))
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
        }
    }
}

/// 日志输出格式。对应 `log.format` 配置项。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// 默认完整格式:时间戳 级别 target: 消息
    #[default]
    Full,
    /// 紧凑格式:省略部分字段
    Compact,
    /// 多行美化格式,适合开发调试
    Pretty,
    /// JSON 结构化格式,适合日志采集系统
    Json,
}

/// 终端输出目标。对应 `log.console.target` 配置项。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleTarget {
    /// 标准输出(默认)
    #[default]
    Stdout,
    /// 标准错误
    Stderr,
}

/// 终端日志配置。对应 `log.console` 配置项。
///
/// 终端输出默认关闭;开启后日志会同时写入文件与终端(双写)。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConsoleConfig {
    /// 是否启用终端输出,默认 false。
    #[serde(default)]
    pub enabled: bool,

    /// 终端输出目标,默认 [`ConsoleTarget::Stdout`]。
    #[serde(default)]
    pub target: ConsoleTarget,
}

/// ANSI 颜色模式。对应 `log.ansi` 配置项。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AnsiMode {
    /// 终端支持时启用(默认)
    #[default]
    Auto,
    /// 总是启用
    Always,
    /// 总是禁用
    Never,
}

/// 文件日志轮转策略。对应 `log.file.rotation` 配置项。
///
/// 注意:底层基于 tracing-appender,仅支持按**时间**轮转;
/// 按**大小**轮转暂不支持(如需要需引入额外组件)。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogRotation {
    /// 不轮转,所有日志写入同一文件
    Never,
    /// 每小时轮转
    Hourly,
    /// 每天轮转(默认)
    #[default]
    Daily,
}

/// 文件日志配置。对应 `log.file` 配置项,默认启用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileLogConfig {
    /// 是否启用文件输出,默认 true。
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// 日志文件路径,默认 `logs/galax.log`。
    #[serde(default = "FileLogConfig::default_path")]
    pub path: String,

    /// 轮转策略,默认每天。详见 [`LogRotation`]。
    #[serde(default)]
    pub rotation: LogRotation,

    /// 最多保留的轮转日志文件数量, 默认 10 (0 表示不自动清理)。
    #[serde(default = "FileLogConfig::default_max_files")]
    pub max_files: usize,
}

impl FileLogConfig {
    fn default_path() -> String {
        "logs/galax.log".to_string()
    }

    fn default_max_files() -> usize {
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

/// 时间戳配置。对应 `log.timestamp` 配置项。
///
/// 第一版仅控制是否输出时间戳;精度与时区(utc/local)暂未开放配置,
/// 使用 tracing-subscriber 默认的 RFC3339 UTC。
/// 后续如需精确控制精度或本地时区,再引入 chrono。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimestampConfig {
    /// 是否输出时间戳,默认 true。
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for TimestampConfig {
    fn default() -> Self {
        TimestampConfig { enabled: true }
    }
}

/// 日志子系统配置。对应静态启动配置 `gateway.yaml` 的 `log` 段。
///
/// 所有字段均带默认值,不配置 `log` 段时整体回落到合理默认
/// (文件输出 + full + info 过滤,日志写入 `logs/galax.log`,终端不输出)。
///
/// **级别优先级**:[`level`](Self::level) > `RUST_LOG` 环境变量 > 内置默认 `"info"`。
///
/// 该配置为启动期一次性读取的静态配置,不支持运行时热更新,修改后需重启生效。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogConfig {
    /// 级别过滤器,语法同 `RUST_LOG`,支持 per-module,例如
    /// `"info,nacos_sdk=error,tracing=warn"`。
    ///
    /// 为 `None` 时回落到 `RUST_LOG` 环境变量,再回落到内置默认 `"info"`。
    #[serde(default)]
    pub level: Option<String>,

    /// 输出格式,默认 [`LogFormat::Full`]。
    #[serde(default)]
    pub format: LogFormat,

    /// 文件日志配置,默认启用(写入 `logs/galax.log`)。
    #[serde(default)]
    pub file: FileLogConfig,

    /// 终端日志配置,默认关闭。开启后与文件双写。
    #[serde(default)]
    pub console: ConsoleConfig,

    /// 时间戳配置。
    #[serde(default)]
    pub timestamp: TimestampConfig,

    /// 是否显示 module path(target),默认 true。
    #[serde(default = "default_true")]
    pub show_target: bool,

    /// 是否显示线程名与线程 id,默认 false。
    #[serde(default)]
    pub show_thread: bool,

    /// ANSI 颜色模式,默认 [`AnsiMode::Auto`]。
    #[serde(default)]
    pub ansi: AnsiMode,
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
        }
    }
}

/// 可观测性配置。对应静态启动配置 `gateway.yaml` 的 `observability` 段。
///
/// 控制管理端口(健康检查 + Prometheus 指标暴露)的启用与监听地址。
/// 该配置为启动期一次性读取的静态配置,不支持运行时热更新,修改后需重启生效。
///
/// **管理面与数据面隔离**:管理端口独立于业务代理 `port`,不在代理热路径增加路径判断,
/// 且可通过网络策略限定仅 K8s 节点与监控系统可达,避免管理端点暴露给业务调用方。
///
/// 未配置 `observability` 段时回落到 [`Default`],其中 `enabled = false`(不启用管理端口),
/// 保持向后兼容;需显式 `enabled: true` 开启。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservabilityConfig {
    /// 是否启用管理端口,默认 false。
    #[serde(default)]
    pub enabled: bool,

    /// 管理端口,默认 9000。必须与业务 `port` 不同。监听地址固定 "0.0.0.0"。
    #[serde(default = "ObservabilityConfig::default_port")]
    pub port: u16,

    /// Prometheus 指标暴露路径,默认 "/metrics"。
    #[serde(default = "ObservabilityConfig::default_metrics_path")]
    pub metrics_path: String,

    /// liveness 探针路径(进程存活),默认 "/live"。
    #[serde(default = "ObservabilityConfig::default_live_path")]
    pub live_path: String,

    /// readiness 探针路径(是否就绪接流),默认 "/ready"。
    #[serde(default = "ObservabilityConfig::default_ready_path")]
    pub ready_path: String,

    /// 综合健康快照路径(返回 JSON),默认 "/health"。
    #[serde(default = "ObservabilityConfig::default_health_path")]
    pub health_path: String,
}

/// 控制台管理服务配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminConsoleConfig {
    /// 是否启用控制台,默认 false。
    #[serde(default)]
    pub enabled: bool,

    /// 控制台服务监听端口,默认 9001。必须与业务端口及可观测性端口不同。监听地址固定 "0.0.0.0"。
    #[serde(default = "AdminConsoleConfig::default_port")]
    pub port: u16,

    /// JWT 签名密钥。启用控制台时必填,长度须 ≥32 字节(HS256 安全强度)。
    /// 多节点高可用时各节点必须配置同一值。由用户自行生成随机密钥并填入。
    #[serde(default)]
    pub jwt_secret: String,

    /// 可选 TLS 证书 PEM 文件路径。配置后控制台以 HTTPS 监听(登录密码与
    /// 会话 token 不再明文传输);未配置则保持 HTTP(生产建议经反代终结 TLS)。
    #[serde(default)]
    pub tls_cert: Option<String>,

    /// 可选 TLS 私钥 PEM 文件路径。须与 `tls_cert` 成对配置。
    #[serde(default)]
    pub tls_key: Option<String>,
}

impl AdminConsoleConfig {
    fn default_port() -> u16 {
        9001
    }
}

impl Default for AdminConsoleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: Self::default_port(),
            jwt_secret: String::new(),
            tls_cert: None,
            tls_key: None,
        }
    }
}

impl ObservabilityConfig {
    fn default_port() -> u16 {
        9000
    }

    fn default_metrics_path() -> String {
        "/metrics".to_string()
    }

    fn default_live_path() -> String {
        "/live".to_string()
    }

    fn default_ready_path() -> String {
        "/ready".to_string()
    }

    fn default_health_path() -> String {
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

/// 明文 HTTP 监听配置。对应静态启动配置 `gateway.yaml` 的 `http` 段。
///
/// 控制网关是否监听明文 HTTP 业务端口。该配置为启动期一次性读取的静态配置,
/// 不支持运行时热更新,修改后需重启生效。
///
/// 与 [`TlsConfig`] 相互独立:可单独启用、同时启用(双栈)或仅启用其一;
/// 但至少需要启用一个,否则 [`GatewayConfig::validate`] 校验失败。
///
/// 未配置 `http` 段时回落到 [`Default`](默认关闭;仅配 tls 时为纯 HTTPS,
/// 与 tls 同时缺席则启动校验显式报错「至少需要启用一个」)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpConfig {
    /// 是否启用明文 HTTP 监听,默认 true。
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// 明文 HTTP 监听端口,默认 8000。监听地址固定 "0.0.0.0"。
    #[serde(default = "HttpConfig::default_port")]
    pub port: u16,
}

impl HttpConfig {
    fn default_port() -> u16 {
        8000
    }
}

impl Default for HttpConfig {
    /// 整个 `http` 段缺席时的回落值。**默认关闭**:仅配置 `tls:` 段(HTTPS-only
    /// 意图)却省略 http 段时,不应默默多监听一个明文 8000 端口把流量暴露在明文下。
    /// 写了 http 段但省略 `enabled` 时仍走字段级 `default_true`(向后兼容部分配置);
    /// 此处只影响「http 段整体缺席」——此时与 tls 同时缺席会触发启动校验
    /// 「至少需要启用一个监听端口」的显式报错,而非静默无监听。
    fn default() -> Self {
        HttpConfig {
            enabled: false,
            port: Self::default_port(),
        }
    }
}

/// 下游 TLS 终止配置。对应静态启动配置 `gateway.yaml` 的 `tls` 段。
///
/// 控制网关是否额外监听一个 HTTPS(TLS) 端口,在网关侧终结 TLS。启用后,
/// TLS listener 挂载到与明文 HTTP 相同的 `HttpProxyService` 上,共享路由树与
/// 插件链——这是 Pingora `Listeners` 原生支持的多端点能力,无需额外接线。
///
/// 该配置为启动期一次性读取的静态配置,不支持运行时热更新,修改后需重启生效。
/// **证书/私钥在启动期一次性加载,变更需重启**;后续如需运行期热更新证书,
/// 可扩展 SNI 回调(`TlsAcceptCallbacks`,仅 openssl/boringssl 后端支持)。
///
/// TLS 版本与密码套件锁定为 [Mozilla Intermediate](https://wiki.mozilla.org/Security/Server_Side_TLS#Intermediate_compatibility_.28recommended.29)
/// 兼容配置(TLS 1.2 + 1.3),由 `TlsSettings::intermediate` 提供,不开放自定义。
///
/// 未配置 `tls` 段时回落到 [`Default`](默认不启用),仅明文 HTTP,保持向后兼容;
/// 需显式 `enabled: true` 开启。
///
/// **与上游 TLS 的关系**:本字段控制「下游终结」(客户端→网关);
/// 「上游加密」(网关→后端)由路由 `uri` 的 scheme(`lb://` vs `lbs://`)决定,
/// 二者独立。启用 openssl feature 后,上游 TLS 能力随之自动可用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsConfig {
    /// 是否启用下游 TLS 终止(HTTPS 监听),默认 false。
    #[serde(default)]
    pub enabled: bool,

    /// TLS 监听端口,默认 8443。启用时必须与 `http.port` 和 `observability.port` 不同。
    /// 监听地址固定 "0.0.0.0"。
    #[serde(default = "TlsConfig::default_port")]
    pub port: u16,

    /// PEM 格式证书文件路径。启用 TLS 时必填,启动校验会检查文件存在性。
    #[serde(default)]
    pub cert: String,

    /// PEM 格式私钥文件路径。启用 TLS 时必填,启动校验会检查文件存在性。
    #[serde(default)]
    pub key: String,

    /// 是否启用下游 HTTP/2 支持，为了保障兼容性默认关闭，可显式开启
    #[serde(default)]
    pub enable_h2: bool,
}

impl TlsConfig {
    fn default_port() -> u16 {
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
///
/// 遵循「静态-动态」分层原则:此处只保留启动必需的、变更频率极低的字段;
/// 与业务规则相关的路由、全局插件、服务级策略等已迁移至动态配置源
/// (参见 [`crate::dynamic::DynamicConfig`]),支持运行期热更新。
#[derive(Debug, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// 明文 HTTP 监听配置。未配置时回落到 [`HttpConfig::default`](默认关闭,
    /// 防止「只配 TLS」时默默多监听明文 8000)。
    #[serde(default)]
    pub http: HttpConfig,

    /// 下游 TLS 终止(HTTPS 监听)配置。未配置时回落到 [`TlsConfig::default`](默认不启用)。
    #[serde(default)]
    pub tls: TlsConfig,

    /// 服务发现多源配置列表(为空则不启用服务发现,直连模式)
    #[serde(default)]
    pub discovery: Vec<DiscoveryConfig>,

    /// 是否开启「服务发现衍生的兜底路由」自动同步,默认 false。
    ///
    /// 该开关与动态配置源相互独立:即使 `dynamic_config` 已经承担了路由的动态化,
    /// 仍可通过打开此开关,让服务发现新增的服务自动获得一条 `/<service>/**` 兜底路由,
    /// 避免每接入一个新服务都要手动写路由 YAML。
    #[serde(default)]
    pub dynamic_route: bool,

    /// 控制面(后台)服务线程数:ConfigStore / 动态路由同步 / 健康检查 / MCP 刷新 /
    /// 控制台 / 可观测性等非数据面服务的 tokio worker 数,默认 1。
    ///
    /// 这些服务都是单循环或低并发负载,1 个 worker 足够;数据面代理的线程数由
    /// `pingora.threads` 控制。调大仅在你观察到某个控制面服务成为瓶颈时才有意义。
    /// pingora 的 `threads()` 默认回落到全局 `pingora.threads`,不加此开关会令
    /// 每个后台服务都占满数据面线程数(线程数被服务数成倍放大)。
    #[serde(default = "GatewayConfig::default_background_threads")]
    pub background_threads: usize,

    /// 动态配置源规格
    pub dynamic_config: DynamicConfigSpec,

    /// Pingora 原生服务器配置(可选),可以直接序列化并透明赋给 Pingora Server
    pub pingora: Option<pingora::server::configuration::ServerConf>,

    /// 连接超时配置。对应静态启动配置 `gateway.yaml` 的 `timeout` 段。
    ///
    /// 该配置为启动期一次性读取的静态配置，不支持运行时热更新，修改后需重启生效。
    ///
    /// **优先级**：路由级 `timeout`（`RouteDefinition.timeout`） > 此处全局 `idle` >
    /// 内置默认（HTTP 路由 30s，WebSocket 路由 300s）。
    ///
    /// **语义说明**：`idle` 同时作用于 HTTP 连接池清理与 WebSocket 升级后连接的空闲检测。
    /// 网关内部按协议映射到 Pingora 的不同超时字段：
    /// - HTTP 路由：映射到 `idle_timeout`（连接池空闲清理）+ `read_timeout`（慢速攻击防护）；
    /// - WebSocket 路由：映射到 `read_timeout` / `write_timeout`（升级后连接独占，不走连接池）。
    ///
    /// 未配置时回落到 [`TimeoutConfig::default`]（全部使用内置默认值）。
    /// 详见 `docs/timeout_design.md`。
    #[serde(default)]
    pub timeout: TimeoutConfig,

    /// 日志子系统配置。未配置时回落到 [`LogConfig::default`]。
    #[serde(default)]
    pub log: LogConfig,

    /// 可观测性配置(管理端口:健康检查 + Prometheus 指标暴露)。
    /// 未配置时回落到 [`ObservabilityConfig::default`](默认不启用管理端口)。
    #[serde(default)]
    pub observability: ObservabilityConfig,

    /// 控制台服务配置。未配置时使用默认值（不启用，端口 9001）。
    #[serde(default)]
    pub console: AdminConsoleConfig,
}

impl GatewayConfig {
    /// `background_threads` 默认值:控制面服务 1 个 tokio worker 即可。
    fn default_background_threads() -> usize {
        1
    }

    /// 配合 Pingora 命令行参数 Opt，尝试从其指定的路径加载配置文件。
    /// 如果 Opt 中未指定 conf 路径，则默认加载当前目录下的 "gateway.yaml" 兜底。
    pub fn load_from_opt(opt: &pingora::server::configuration::Opt) -> anyhow::Result<Self> {
        let config_path = opt.conf.as_deref().unwrap_or("gateway.yaml");

        let file = File::open(config_path)
            .with_context(|| format!("打开配置文件 {} 失败", config_path))?;
        let config: Self = serde_yaml::from_reader(file)
            .with_context(|| format!("解析配置文件 {} 失败", config_path))?;
        config
            .validate()
            .with_context(|| format!("配置文件 {} 语义校验失败", config_path))?;

        Ok(config)
    }

    /// 校验静态启动配置语义。在 [`load_from_opt`](Self::load_from_opt) 反序列化后调用,
    /// 实现"启动即暴露问题",避免运行时才因非法配置失败。
    pub fn validate(&self) -> anyhow::Result<()> {
        self.ensure_at_least_one_listener()?;
        self.validate_dynamic_config()?;
        self.validate_http_port()?;
        self.validate_tls()?;
        self.validate_observability()?;
        self.ensure_no_port_conflict()?;
        self.validate_console()?;
        self.validate_discovery()?;
        // background_threads=0 会让 tokio worker_threads(0) 在运行时 panic,
        // 配置期显式拒绝。
        if self.background_threads == 0 {
            anyhow::bail!("background_threads 必须大于 0");
        }
        Ok(())
    }

    /// 静态启动配置的 discovery 段校验:空 server_addr/domain、重复 id、
    /// Static 空服务表等配置笔误必须在启动期 fail-fast,而非推迟到运行期
    /// build 才失败(与 load_from_opt 的「启动即暴露问题」承诺一致)。
    ///
    /// 启动配置允许省略 id(由 [`DiscoveryConfig::ensure_id`] 兜底生成,种子写入
    /// ConfigStore 时生效),故先按生成结果再校验唯一性——直接校验会误拒
    /// 合法的省略 id 配置,与运行期实际使用的 id 集合一致。
    fn validate_discovery(&self) -> anyhow::Result<()> {
        if self.discovery.is_empty() {
            return Ok(());
        }
        let mut sources = self.discovery.clone();
        for s in sources.iter_mut() {
            s.ensure_id();
        }
        for s in &sources {
            galax_common::validate_discovery_source_entity(s)
                .with_context(|| format!("discovery 段发现源 [id={}] 校验失败", s.id()))?;
        }
        let mut seen: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(sources.len());
        for s in &sources {
            if !seen.insert(s.id()) {
                anyhow::bail!("discovery 段发现源 id 重复: {}", s.id());
            }
        }
        Ok(())
    }

    /// 至少启用一个业务监听端口(明文 HTTP 或 TLS),否则网关无入口。
    fn ensure_at_least_one_listener(&self) -> anyhow::Result<()> {
        if !self.http.enabled && !self.tls.enabled {
            anyhow::bail!("至少需要启用一个业务监听端口:http.enabled 或 tls.enabled");
        }
        Ok(())
    }

    /// 动态配置源规格校验:File 的 path、Nacos 的 server_addr/data_id 非空。
    fn validate_dynamic_config(&self) -> anyhow::Result<()> {
        match &self.dynamic_config {
            DynamicConfigSpec::File { path } => {
                if path.trim().is_empty() {
                    anyhow::bail!("动态配置源 File 的 path 不能为空");
                }
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => {
                if server_addr.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 server_addr 不能为空");
                }
                if data_id.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 data_id 不能为空");
                }
            }
            DynamicConfigSpec::Mysql { url } => {
                if url.trim().is_empty() {
                    anyhow::bail!("动态配置源 Mysql 的 url 不能为空");
                }
            }
        }
        Ok(())
    }

    /// 明文 HTTP 监听校验:启用时端口非零。
    fn validate_http_port(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.http.port == 0 {
            anyhow::bail!("http.port 不能为 0");
        }
        Ok(())
    }

    /// 下游 TLS 终止校验:启用时端口非零、证书/私钥路径非空且文件存在。
    fn validate_tls(&self) -> anyhow::Result<()> {
        if !self.tls.enabled {
            return Ok(());
        }
        if self.tls.port == 0 {
            anyhow::bail!("tls.port 不能为 0");
        }
        if self.tls.cert.trim().is_empty() {
            anyhow::bail!("tls.cert 路径不能为空");
        }
        if self.tls.key.trim().is_empty() {
            anyhow::bail!("tls.key 路径不能为空");
        }
        // 提前检查文件存在性,避免 Pingora 在 listener build 阶段才 panic
        std::fs::metadata(&self.tls.cert)
            .with_context(|| format!("tls.cert 文件不存在: {}", self.tls.cert))?;
        std::fs::metadata(&self.tls.key)
            .with_context(|| format!("tls.key 文件不存在: {}", self.tls.key))?;
        Ok(())
    }

    /// 可观测性管理端口校验:启用时端口非零且不与业务端口冲突。
    fn validate_observability(&self) -> anyhow::Result<()> {
        if !self.observability.enabled {
            return Ok(());
        }
        if self.observability.port == 0 {
            anyhow::bail!("observability.port 不能为 0");
        }
        if self.http.enabled && self.observability.port == self.http.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 http.port 相同",
                self.observability.port
            );
        }
        if self.tls.enabled && self.observability.port == self.tls.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 tls.port 相同",
                self.observability.port
            );
        }
        // 四个管理端点路径必须互异且以 / 开头:路径相同(如 live 与 metrics
        // 都配 /live)时响应 if-else 链让先匹配者恒胜出,另一端点静默失效;
        // 不以 / 开头则与内部比较逻辑不匹配,配置期静默失配。
        let paths = [
            ("live_path", self.observability.live_path.as_str()),
            ("ready_path", self.observability.ready_path.as_str()),
            ("health_path", self.observability.health_path.as_str()),
            ("metrics_path", self.observability.metrics_path.as_str()),
        ];
        for (name, path) in paths {
            if !path.starts_with('/') {
                anyhow::bail!("observability.{name} ({path}) 必须以 / 开头");
            }
        }
        for i in 0..paths.len() {
            for j in (i + 1)..paths.len() {
                if paths[i].1 == paths[j].1 {
                    anyhow::bail!(
                        "observability.{} ({}) 与 observability.{} 路径相同,管理端点必须互异",
                        paths[i].0,
                        paths[i].1,
                        paths[j].0
                    );
                }
            }
        }
        Ok(())
    }

    /// 明文 HTTP 与 TLS 端口不能相同(双栈模式下必须互异)。
    fn ensure_no_port_conflict(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.tls.enabled && self.http.port == self.tls.port {
            anyhow::bail!("http.port ({}) 不能与 tls.port 相同", self.http.port);
        }
        Ok(())
    }

    /// 控制台端口校验:启用时端口非零且不与业务/可观测性端口冲突。
    ///
    /// console 服务延迟绑定端口(须等 config_store 就绪后 `TcpListener::bind`),
    /// 冲突不会在启动期立即暴露,而是运行期 `AddrInUse`;此处提前校验,把问题前置到启动期。
    fn validate_console(&self) -> anyhow::Result<()> {
        if !self.console.enabled {
            return Ok(());
        }
        if self.console.port == 0 {
            anyhow::bail!("console.port 不能为 0");
        }
        // console 服务延迟到 config_store 就绪后才绑定端口(service.rs),持久性
        // 端口占用(AddrInUse)在运行期只会无限重试、不 fail-fast。此处启动期
        // 预绑定探测:立即 bind-and-drop,端口已被占用即显式报错。
        {
            let addr = format!("0.0.0.0:{}", self.console.port);
            std::net::TcpListener::bind(&addr).map_err(|e| {
                anyhow::anyhow!(
                    "console.port {} 绑定失败: {e};请确认端口未被占用后重试",
                    self.console.port
                )
            })?;
        }
        // jwt_secret 必填:base64 编码,解码后须 ≥32 字节(HS256 安全强度)。
        // 多节点部署各节点必须配置同一值。由用户自行生成随机密钥并填入,
        // 如 `openssl rand -base64 32`(生成 32 字节随机数的 base64 编码)。
        let jwt_secret = self.console.jwt_secret.trim();
        if jwt_secret.is_empty() {
            anyhow::bail!("console.jwt_secret 不能为空,请配置一个 base64 编码的 ≥32 字节随机密钥");
        }
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(jwt_secret)
            .map_err(|e| anyhow::anyhow!("console.jwt_secret 不是合法的 base64: {e}"))?;
        if decoded.len() < 32 {
            anyhow::bail!(
                "console.jwt_secret 解码后长度不足:须 ≥32 字节(当前 {}),请配置一个更长的随机密钥",
                decoded.len()
            );
        }
        // 仓库内置默认密钥(gateway.yaml 随仓库分发,见 gateway.yaml 示例):该值公开
        // 可知,使用它意味着任何看过仓库的人都能伪造 console 的 admin JWT。合法但
        // 强烈不建议——此处警告而非拒绝,本地开发/演示仍可直接运行,生产必须更换。
        const SHIPPED_DEFAULT_SECRET: &str = "7KTYe9kTSMg0ck/fSuE7N42S7IAxadxZkWLGGXeVZHY=";
        if jwt_secret == SHIPPED_DEFAULT_SECRET {
            log::warn!(
                "console.jwt_secret 使用的是仓库内置默认密钥,该值公开可知,任何看过仓库的人 \
                 都能伪造管理员令牌。生产环境必须更换:`openssl rand -base64 32` 生成随机密钥"
            );
        }
        // TLS 证书/私钥须成对配置;配置了 TLS 时文件须存在(启动期 fail-fast,
        // 避免运行期 HTTPS 监听静默失败回退 HTTP)。
        match (&self.console.tls_cert, &self.console.tls_key) {
            (Some(c), Some(k)) => {
                if !std::path::Path::new(c).is_file() {
                    anyhow::bail!("console.tls_cert 文件不存在: {c}");
                }
                if !std::path::Path::new(k).is_file() {
                    anyhow::bail!("console.tls_key 文件不存在: {k}");
                }
            }
            (None, None) => {}
            (Some(_), None) => anyhow::bail!("console.tls_cert 已配置但 tls_key 缺失,须成对配置"),
            (None, Some(_)) => anyhow::bail!("console.tls_key 已配置但 tls_cert 缺失,须成对配置"),
        }
        if self.http.enabled && self.console.port == self.http.port {
            anyhow::bail!("console.port ({}) 不能与 http.port 相同", self.console.port);
        }
        if self.tls.enabled && self.console.port == self.tls.port {
            anyhow::bail!("console.port ({}) 不能与 tls.port 相同", self.console.port);
        }
        if self.observability.enabled && self.console.port == self.observability.port {
            anyhow::bail!(
                "console.port ({}) 不能与 observability.port 相同",
                self.console.port
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_port(port: u16) -> GatewayConfig {
        GatewayConfig {
            http: HttpConfig {
                enabled: true,
                port,
            },
            tls: TlsConfig::default(),
            discovery: vec![],
            dynamic_route: false,
            background_threads: 1,
            dynamic_config: DynamicConfigSpec::File {
                path: "x.yaml".to_string(),
            },
            pingora: None,
            timeout: TimeoutConfig::default(),
            log: LogConfig::default(),
            observability: ObservabilityConfig::default(),
            console: AdminConsoleConfig {
                jwt_secret: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_string(),
                ..Default::default()
            },
        }
    }

    /// 构造一个 TLS 已启用、cert/key 指向真实存在文件的配置(内容不校验,仅查存在性)。
    /// 复用本 crate 的 Cargo.toml 作为「存在的文件」占位,避免引入临时文件依赖。
    fn cfg_with_tls_enabled() -> GatewayConfig {
        let existing = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let mut cfg = cfg_with_port(8000);
        cfg.tls.enabled = true;
        cfg.tls.port = 8443;
        cfg.tls.cert = existing.to_string();
        cfg.tls.key = existing.to_string();
        cfg
    }

    #[test]
    fn test_validate_rejects_zero_port() {
        let cfg = cfg_with_port(0);
        let err = cfg.validate().expect_err("http.port=0 应校验失败");
        assert!(
            format!("{:?}", err).contains("http.port"),
            "错误信息应提示 http.port,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_accepts_nonzero_port() {
        let cfg = cfg_with_port(8000);
        assert!(cfg.validate().is_ok(), "非零端口应通过校验");
    }

    #[test]
    fn test_validate_rejects_no_listener() {
        // 明文 HTTP 与 TLS 均未启用,应校验失败
        let mut cfg = cfg_with_port(8000);
        cfg.http.enabled = false;
        let err = cfg.validate().expect_err("无任何监听端口应校验失败");
        assert!(
            format!("{:?}", err).contains("至少需要启用一个"),
            "错误信息应提示至少启用一个监听端口,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_accepts_https_only() {
        // 纯 HTTPS 模式:关闭明文 HTTP,仅 TLS,应通过校验
        let mut cfg = cfg_with_tls_enabled();
        cfg.http.enabled = false;
        assert!(cfg.validate().is_ok(), "纯 HTTPS 模式应通过校验");
    }

    #[test]
    fn test_validate_rejects_tls_enabled_missing_cert() {
        let mut cfg = cfg_with_tls_enabled();
        cfg.tls.cert = String::new();
        let err = cfg.validate().expect_err("TLS 启用但 cert 为空应校验失败");
        assert!(
            format!("{:?}", err).contains("tls.cert"),
            "错误信息应提示 tls.cert,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_tls_enabled_nonexistent_cert() {
        let mut cfg = cfg_with_tls_enabled();
        cfg.tls.cert = "/path/does/not/exist.crt".to_string();
        let err = cfg.validate().expect_err("TLS cert 文件不存在应校验失败");
        assert!(
            format!("{:?}", err).contains("不存在"),
            "错误信息应提示文件不存在,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_http_tls_port_conflict() {
        // 双栈模式下 http.port 与 tls.port 相同应校验失败
        let mut cfg = cfg_with_tls_enabled();
        cfg.tls.port = cfg.http.port;
        let err = cfg.validate().expect_err("http/tls 端口冲突应校验失败");
        assert!(
            format!("{:?}", err).contains("不能与 tls.port 相同"),
            "错误信息应提示端口冲突,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_file_path() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::File {
            path: "   ".to_string(),
        };
        let err = cfg.validate().expect_err("空 path 应校验失败");
        assert!(
            format!("{:?}", err).contains("path"),
            "错误信息应提示 path,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_nacos_server_addr() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: "".to_string(),
            namespace: None,
            group: None,
            data_id: "gateway.yaml".to_string(),
            username: None,
            password: None,
        };
        let err = cfg.validate().expect_err("空 server_addr 应校验失败");
        assert!(
            format!("{:?}", err).contains("server_addr"),
            "错误信息应提示 server_addr,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_nacos_data_id() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: "127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            data_id: "  ".to_string(),
            username: None,
            password: None,
        };
        let err = cfg.validate().expect_err("空 data_id 应校验失败");
        assert!(
            format!("{:?}", err).contains("data_id"),
            "错误信息应提示 data_id,实际:{}",
            err
        );
    }

    #[test]
    fn test_log_file_config_default_max_files() {
        let yaml = r#"
        enabled: true
        path: "logs/test.log"
        "#;
        let cfg: FileLogConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.max_files, 10);
    }

    #[test]
    fn test_validate_rejects_console_zero_port() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        cfg.console.port = 0;
        let err = cfg.validate().expect_err("console.port=0 应校验失败");
        assert!(
            format!("{:?}", err).contains("console.port"),
            "错误信息应提示 console.port,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_console_http_port_conflict() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        cfg.console.port = 8000;
        let err = cfg
            .validate()
            .expect_err("console.port 与 http.port 冲突应校验失败");
        assert!(
            format!("{:?}", err).contains("console.port"),
            "错误信息应提示 console.port,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_accepts_console_distinct_port() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        // 测试专属端口:validate_console 会做真实 bind 探测,
        // 不能用 9001(与本机运行中的网关冲突)
        cfg.console.port = 39001;
        assert!(cfg.validate().is_ok(), "console 独立端口应通过校验");
    }

    #[test]
    fn test_validate_rejects_empty_jwt_secret_when_enabled() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        cfg.console.port = 39002;
        cfg.console.jwt_secret = String::new();
        let err = cfg.validate().expect_err("空 jwt_secret 应校验失败");
        assert!(
            format!("{err:?}").contains("jwt_secret"),
            "期望错误信息提示 jwt_secret,实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_rejects_invalid_base64_jwt_secret() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        cfg.console.port = 39003;
        // 含空格与非法字符,非合法 base64
        cfg.console.jwt_secret = "not valid base64 !!!".to_string();
        let err = cfg
            .validate()
            .expect_err("非法 base64 的 jwt_secret 应校验失败");
        assert!(
            format!("{err:?}").contains("base64"),
            "期望错误信息提示 base64,实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_rejects_short_jwt_secret() {
        let mut cfg = cfg_with_port(8000);
        cfg.console.enabled = true;
        cfg.console.port = 39004;
        // 合法 base64 但解码后仅 9 字节(<32)
        cfg.console.jwt_secret = "0123456789ab".to_string();
        let err = cfg
            .validate()
            .expect_err("解码后 <32 字节的 jwt_secret 应校验失败");
        assert!(
            format!("{err:?}").contains("32"),
            "期望错误信息提示长度不足,实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_rejects_empty_nacos_discovery_server_addr() {
        // 启动配置 discovery 段:空 server_addr 必须启动期 fail-fast,
        // 不得推迟到运行期 build 才报错
        let mut cfg = cfg_with_port(8000);
        cfg.discovery = vec![DiscoveryConfig::Nacos {
            id: "n1".to_string(),
            server_addr: "  ".to_string(),
            namespace: None,
            group: None,
            username: None,
            password: None,
        }];
        let err = cfg.validate().expect_err("空 server_addr 应校验失败");
        assert!(
            format!("{err:?}").contains("server_addr"),
            "期望错误信息提示 server_addr,实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_rejects_duplicate_discovery_ids() {
        // 省略 id 的源经 ensure_id 兜底后若碰撞(两个同服务的 Static 空源
        // 都会生成 "static-"),必须拒绝而非运行期互相覆盖
        let mut cfg = cfg_with_port(8000);
        cfg.discovery = vec![
            DiscoveryConfig::Static {
                id: "".to_string(),
                services: std::collections::HashMap::from([("svc".to_string(), vec![])]),
            },
            DiscoveryConfig::Static {
                id: "".to_string(),
                services: std::collections::HashMap::from([("svc".to_string(), vec![])]),
            },
        ];
        let err = cfg.validate().expect_err("重复发现源 id 应校验失败");
        assert!(
            format!("{err:?}").contains("重复"),
            "期望错误信息提示重复,实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_accepts_valid_discovery() {
        // 合法 discovery 段(省略 id,由 ensure_id 兜底)应通过校验
        let mut cfg = cfg_with_port(8000);
        cfg.discovery = vec![DiscoveryConfig::Static {
            id: "".to_string(),
            services: std::collections::HashMap::from([("svc".to_string(), vec![])]),
        }];
        assert!(cfg.validate().is_ok(), "合法 discovery 段应通过校验");
    }
}
