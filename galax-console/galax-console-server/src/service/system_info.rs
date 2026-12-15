use serde::{Deserialize, Serialize};

/// 单个监听端口的启用状态与端口号,用于系统信息只读展示。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub enabled: bool,
    pub port: u16,
}

/// 网关运行时系统信息快照。
///
/// 由 `galax` 入口在启动期一次性构造(版本号、启动时间、静态配置关键字段),
/// 经 [`ConsoleService`] 注入 [`AppState`],供系统设置页面只读展示。
/// 全部字段均为静态快照,运行期不变;运行时长由前端基于 `started_at_ms` 自行计算刷新。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// 节点唯一标识（用于节点注册表与多节点运行态查询）
    pub node_id: String,
    /// 节点只读运行态接口外部可达地址
    pub node_api_url: String,
    /// 网关版本号,取自 `galax` crate 的 `CARGO_PKG_VERSION`
    pub version: String,
    /// 编译模式, "debug" 或 "release"
    pub build_profile: String,
    /// 进程启动时间(Unix 毫秒时间戳)
    pub started_at_ms: i64,
    /// 明文 HTTP 监听
    pub http: PortInfo,
    /// 下游 TLS(HTTPS) 监听
    pub tls: PortInfo,
    /// 可观测性管理端口
    pub observability: PortInfo,
    /// 控制台监听端口
    pub console_port: u16,
    /// Pingora 工作线程数
    pub pingora_threads: Option<usize>,
    /// 全局建连超时(秒)
    pub connect_timeout_secs: Option<u64>,
    /// 全局读超时(秒)
    pub read_timeout_secs: Option<u64>,
    /// 全局写超时(秒)
    pub write_timeout_secs: Option<u64>,
    /// 全局空闲超时(秒)
    pub idle_timeout_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 空闲探测时间(秒)
    pub tcp_keepalive_idle_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 探测间隔(秒)
    pub tcp_keepalive_interval_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 最大失败次数
    pub tcp_keepalive_count: Option<u64>,
    /// 是否启用服务发现兜底路由自动同步
    pub dynamic_route: bool,
    /// 动态配置源类型:"File" / "Mysql" / "Nacos" / "Etcd"
    pub dynamic_config_type: String,
    /// 动态配置源详情:按后端类型展示不含凭据的定位信息
    pub dynamic_config_detail: String,
    /// 已配置的服务发现源类型列表
    pub discovery_types: Vec<String>,
    /// 日志级别过滤器(配置值,未配置时显示默认 info)
    pub log_level: String,
    /// 日志输出格式
    pub log_format: String,
}

impl SystemInfo {
    /// 从网关静态配置中提取快照并映射构建为系统信息。
    ///
    /// `started_at_ms`(进程启动时间)与 `pingora_threads`(Pingora 工作线程数)均在函数内部
    /// 直接获取,调用方无需提前收集,避免向入口 `main` 泄漏系统信息的组装细节。
    ///
    /// 须在 `config.pingora` 被 `take` 消费之前调用,否则工作线程数将读为 `None`。
    pub fn from_config(
        config: &galax_config::GatewayConfig,
        version: String,
        build_profile: String,
    ) -> Self {
        // 进程启动时间:以本快照构造时刻近似。配置加载与引擎初始化耗时尚不足秒级,
        // 对前端"运行时长"展示无意义;以此换取 main 无需前向收集并穿透传参。
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let pingora_threads = config
            .pingora
            .as_ref()
            .and_then(|v| v.get("threads"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        let (dynamic_config_type, dynamic_config_detail) = match &config.dynamic_config {
            galax_config::DynamicConfigSpec::File { path } => ("File".to_string(), path.clone()),
            galax_config::DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => (
                "Nacos".to_string(),
                format!("{} (data_id={})", server_addr, data_id),
            ),
            galax_config::DynamicConfigSpec::Mysql { url, .. } => (
                "Mysql".to_string(),
                // 脱敏连接串中的用户名:密码段，避免凭证明文出现在系统信息页
                galax_model::secret::mask_mysql_url(url),
            ),
            galax_config::DynamicConfigSpec::Etcd { endpoints, key, .. } => (
                "Etcd".to_string(),
                format!("{} (key={})", endpoints.join(","), key),
            ),
        };
        let discovery_types = config
            .discovery
            .iter()
            .map(|d| d.type_name().to_string())
            .collect::<Vec<_>>();
        let log_format = match config.log.format {
            galax_config::LogFormat::Full => "full",
            galax_config::LogFormat::Compact => "compact",
            galax_config::LogFormat::Pretty => "pretty",
            galax_config::LogFormat::Json => "json",
        };

        let tcp_keepalive = config.timeout.tcp_keepalive.as_ref();
        let node_id = config.node.effective_id(config);
        let node_api_url = config.node.effective_api_url(config);

        Self {
            node_id,
            node_api_url,
            version,
            build_profile,
            started_at_ms,
            http: PortInfo {
                enabled: config.http.enabled,
                port: config.http.port,
            },
            tls: PortInfo {
                enabled: config.tls.enabled,
                port: config.tls.port,
            },
            observability: PortInfo {
                enabled: config.observability.enabled,
                port: config.observability.port,
            },
            console_port: config.console.port,
            pingora_threads,
            connect_timeout_secs: config.timeout.connect,
            read_timeout_secs: config.timeout.read,
            write_timeout_secs: config.timeout.write,
            idle_timeout_secs: config.timeout.idle,
            tcp_keepalive_idle_secs: tcp_keepalive.and_then(|tk| tk.idle),
            tcp_keepalive_interval_secs: tcp_keepalive.and_then(|tk| tk.interval),
            tcp_keepalive_count: tcp_keepalive.and_then(|tk| tk.count),
            dynamic_route: config.dynamic_route,
            dynamic_config_type,
            dynamic_config_detail,
            discovery_types,
            log_level: config
                .log
                .level
                .clone()
                .unwrap_or_else(|| "info".to_string()),
            log_format: log_format.to_string(),
        }
    }
}
impl SystemInfo {
    /// 网关数据面监听协议与端口:HTTP 启用优先,否则 TLS(HTTPS)。
    /// 供前端拼接 MCP 接入地址等外部端点,避免硬编码端口与配置漂移。
    pub fn gateway_listen_info(&self) -> (&str, u16) {
        if self.http.enabled {
            ("http", self.http.port)
        } else {
            ("https", self.tls.port)
        }
    }
}
