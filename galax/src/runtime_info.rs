//! 网关静态配置到控制台系统信息快照的映射。
//!
//! 该映射依赖网关启动配置（动态配置源、服务发现源、超时与日志配置等），
//! 因此归属网关自身，而非与数据面解耦的控制台服务 crate。

use galax_config::{DynamicConfigSpec, GatewayConfig, LogFormat};
use galax_console_contracts::{PortInfo, SystemInfo};

/// 从网关静态配置中提取快照并构建系统信息。
///
/// 须在 `config.pingora` 被 `take` 消费之前调用，否则工作线程数将读为 `None`。
pub(crate) fn build_system_info(
    config: &GatewayConfig,
    version: String,
    build_profile: String,
) -> SystemInfo {
    // 进程启动时间以快照构造时刻近似，配置加载与引擎初始化耗时尚不足秒级，
    // 对前端“运行时长”展示无意义。
    let started_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let pingora_threads = config
        .pingora
        .as_ref()
        .and_then(|value| value.get("threads"))
        .and_then(|value| value.as_u64())
        .map(|threads| threads as usize);
    let (dynamic_config_type, dynamic_config_detail) = match &config.dynamic_config {
        DynamicConfigSpec::File { path } => ("File".to_string(), path.clone()),
        DynamicConfigSpec::Nacos {
            server_addr,
            data_id,
            ..
        } => (
            "Nacos".to_string(),
            format!("{} (data_id={})", server_addr, data_id),
        ),
        DynamicConfigSpec::Mysql { url, .. } => (
            "Mysql".to_string(),
            // 脱敏连接串中的用户名:密码段，避免凭证明文出现在系统信息页。
            galax_model::secret::mask_mysql_url(url),
        ),
        DynamicConfigSpec::Etcd { endpoints, key, .. } => (
            "Etcd".to_string(),
            format!("{} (key={})", endpoints.join(","), key),
        ),
    };
    let discovery_types = config
        .discovery
        .iter()
        .map(|item| item.type_name().to_string())
        .collect::<Vec<_>>();
    let log_format = match config.log.format {
        LogFormat::Full => "full",
        LogFormat::Compact => "compact",
        LogFormat::Pretty => "pretty",
        LogFormat::Json => "json",
    };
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
        console_port: config.console.port,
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
        log_format: log_format.to_string(),
    }
}
