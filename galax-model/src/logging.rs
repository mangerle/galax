//! 日志与访问日志配置模型。
//!
//! 本模块仅包含纯 serde 配置类型，供 `galax-config` 启动配置解析与无配置后端依赖的
//! `galax-common` 日志初始化共享，避免基础设施层被迫依赖具体配置中心客户端。

use serde::{Deserialize, Serialize};

/// 反序列化默认值辅助：返回布尔真值。
fn default_true() -> bool {
    true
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
