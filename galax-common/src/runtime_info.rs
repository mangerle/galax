//! 启动配置精简快照到运行态系统信息快照的映射。
//!
//! # 设计原理（Why）
//! 本模块只接收最小化的系统信息输入快照，不直接依赖 `galax-config` 的完整启动配置
//! 模型；这样无 Pingora 的 `galax-common` 基础层不会经由 `galax-config` 传递引入
//! Nacos、etcd、sqlx 等配置后端依赖，同时也让网关与管理端各自维护到输入快照的映射。

use galax_model::TimeoutConfig;
use galax_model::logging::{LogConfig, LogFormat};

use crate::{PortInfo, SystemInfo};

/// 动态配置源系统信息展示描述（已脱敏）。
#[derive(Debug, Clone)]
pub struct DynamicConfigInfo {
    /// 配置源类型，例如 `File` / `Mysql` / `Nacos` / `Etcd`
    pub config_type: String,
    /// 不含凭据的定位信息
    pub detail: String,
}

/// 网关系统信息构建输入快照。
///
/// 仅包含 [`SystemInfo`] 展示需要的数据面启动配置字段。
#[derive(Debug, Clone)]
pub struct GatewaySystemInfoInput {
    pub version: String,
    pub build_profile: String,
    pub http: PortInfo,
    pub tls: PortInfo,
    pub observability: PortInfo,
    pub pingora_threads: Option<usize>,
    pub timeout: TimeoutConfig,
    pub dynamic_route: bool,
    pub dynamic_config: DynamicConfigInfo,
    pub discovery_types: Vec<String>,
    pub log: LogConfig,
}

/// 独立管理端系统信息构建输入快照。
#[derive(Debug, Clone)]
pub struct ConsoleSystemInfoInput {
    pub version: String,
    pub build_profile: String,
    pub dynamic_config: DynamicConfigInfo,
    pub log: LogConfig,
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

/// 从网关系统信息输入快照构建系统信息。
///
/// 调用方须在 `config.pingora` 被 `take` 消费之前提取工作线程数，否则展示为 `None`。
pub fn build_system_info(input: GatewaySystemInfoInput) -> SystemInfo {
    let GatewaySystemInfoInput {
        version,
        build_profile,
        http,
        tls,
        observability,
        pingora_threads,
        timeout,
        dynamic_route,
        dynamic_config,
        discovery_types,
        log,
    } = input;
    let started_at_ms = now_ms();
    let tcp_keepalive = timeout.tcp_keepalive.as_ref();

    SystemInfo {
        version,
        build_profile,
        started_at_ms,
        http,
        tls,
        observability,
        pingora_threads,
        connect_timeout_secs: timeout.connect,
        read_timeout_secs: timeout.read,
        write_timeout_secs: timeout.write,
        idle_timeout_secs: timeout.idle,
        tcp_keepalive_idle_secs: tcp_keepalive.and_then(|item| item.idle),
        tcp_keepalive_interval_secs: tcp_keepalive.and_then(|item| item.interval),
        tcp_keepalive_count: tcp_keepalive.and_then(|item| item.count),
        dynamic_route,
        dynamic_config_type: dynamic_config.config_type,
        dynamic_config_detail: dynamic_config.detail,
        discovery_types,
        log_level: log.level.clone().unwrap_or_else(|| "info".to_string()),
        log_format: log_format_str(log.format).to_string(),
    }
}

/// 从独立管理端系统信息输入快照构建兜底系统信息。
///
/// 管理端不持有数据面监听配置，因此 HTTP/TLS/可观测性端口字段均为未启用状态；
/// 一线节点在线时管理端优先展示节点运行态返回的系统信息。
pub fn build_console_system_info(input: ConsoleSystemInfoInput) -> SystemInfo {
    let ConsoleSystemInfoInput {
        version,
        build_profile,
        dynamic_config,
        log,
    } = input;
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
        dynamic_config_type: dynamic_config.config_type,
        dynamic_config_detail: dynamic_config.detail,
        discovery_types: Vec::new(),
        log_level: log.level.clone().unwrap_or_else(|| "info".to_string()),
        log_format: log_format_str(log.format).to_string(),
    }
}
