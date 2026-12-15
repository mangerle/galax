//! 静态启动配置到运行态系统信息快照的映射。
//!
//! 这里同时提供网关与管理端两种启动配置的映射：网关展示数据面监听、超时与 Pingora
//! 信息；管理端只展示自身版本、配置源与日志信息，不包含数据面监听字段。

use galax_config::{ConsoleServerConfig, DynamicConfigSpec, GatewayConfig, LogFormat};
use galax_model::secret::mask_mysql_url;

use crate::{PortInfo, SystemInfo};

/// 提取动态配置源的展示类型与不含凭据的定位信息。
fn dynamic_config_display(spec: &DynamicConfigSpec) -> (String, String) {
    match spec {
        DynamicConfigSpec::File { path } => ("File".to_string(), path.clone()),
        DynamicConfigSpec::Nacos {
            server_addr,
            data_id,
            ..
        } => (
            "Nacos".to_string(),
            format!("{} (data_id={})", server_addr, data_id),
        ),
        DynamicConfigSpec::Mysql { url, .. } => {
            // 脱敏连接串中的用户名:密码段，避免凭证明文出现在系统信息页。
            ("Mysql".to_string(), mask_mysql_url(url))
        }
        DynamicConfigSpec::Etcd { endpoints, key, .. } => (
            "Etcd".to_string(),
            format!("{} (key={})", endpoints.join(","), key),
        ),
    }
}

fn log_format_str(format: LogFormat) -> &'static str {
    match format {
        LogFormat::Full => "full",
        LogFormat::Compact => "compact",
        LogFormat::Pretty => "pretty",
        LogFormat::Json => "json",
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 从网关静态配置中提取快照并构建系统信息。
///
/// 须在 `config.pingora` 被 `take` 消费之前调用，否则工作线程数将读为 `None`。
pub fn build_system_info(
    config: &GatewayConfig,
    version: String,
    build_profile: String,
) -> SystemInfo {
    let started_at_ms = now_ms();
    let pingora_threads = config
        .pingora
        .as_ref()
        .and_then(|value| value.get("threads"))
        .and_then(|value| value.as_u64())
        .map(|threads| threads as usize);
    let (dynamic_config_type, dynamic_config_detail) =
        dynamic_config_display(&config.dynamic_config);
    let discovery_types = config
        .discovery
        .iter()
        .map(|item| item.type_name().to_string())
        .collect::<Vec<_>>();
    let tcp_keepalive = config.timeout.tcp_keepalive.as_ref();

    SystemInfo {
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
        pingora_threads,
        connect_timeout_secs: config.timeout.connect,
        read_timeout_secs: config.timeout.read,
        write_timeout_secs: config.timeout.write,
        idle_timeout_secs: config.timeout.idle,
        tcp_keepalive_idle_secs: tcp_keepalive.and_then(|item| item.idle),
        tcp_keepalive_interval_secs: tcp_keepalive.and_then(|item| item.interval),
        tcp_keepalive_count: tcp_keepalive.and_then(|item| item.count),
        dynamic_route: config.dynamic_route,
        dynamic_config_type,
        dynamic_config_detail,
        discovery_types,
        log_level: config
            .log
            .level
            .clone()
            .unwrap_or_else(|| "info".to_string()),
        log_format: log_format_str(config.log.format).to_string(),
    }
}

/// 从独立管理端启动配置构建系统信息兜底快照。
///
/// 管理端不持有数据面监听配置，因此 HTTP/TLS/可观测性端口字段均为未启用状态；
/// 一线节点在线时管理端优先展示节点运行态返回的系统信息。
pub fn build_console_system_info(
    config: &ConsoleServerConfig,
    version: String,
    build_profile: String,
) -> SystemInfo {
    let (dynamic_config_type, dynamic_config_detail) =
        dynamic_config_display(&config.dynamic_config);
    SystemInfo {
        version,
        build_profile,
        started_at_ms: now_ms(),
        http: PortInfo {
            enabled: false,
            port: 0,
        },
        tls: PortInfo {
            enabled: false,
            port: 0,
        },
        observability: PortInfo {
            enabled: false,
            port: 0,
        },
        pingora_threads: None,
        connect_timeout_secs: None,
        read_timeout_secs: None,
        write_timeout_secs: None,
        idle_timeout_secs: None,
        tcp_keepalive_idle_secs: None,
        tcp_keepalive_interval_secs: None,
        tcp_keepalive_count: None,
        dynamic_route: false,
        dynamic_config_type,
        dynamic_config_detail,
        discovery_types: Vec::new(),
        log_level: config
            .log
            .level
            .clone()
            .unwrap_or_else(|| "info".to_string()),
        log_format: log_format_str(config.log.format).to_string(),
    }
}
