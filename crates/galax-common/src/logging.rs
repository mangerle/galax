//! 日志子系统初始化。
//!
//! 基于 tracing-subscriber + tracing-log 兼容层:
//! - tracing-subscriber 提供格式化输出与级别过滤;
//! - tracing-log 的 LogTracer 桥接 `log` facade,使现有 `log::` 宏(及 Pingora 内部日志)
//!   零改动接入,与 `tracing::` 宏统一走同一 subscriber 与同一套 filter。
//!
//! 全局 subscriber 仅可安装一次,故 [`init_logger`] 只在启动配置(`gateway.yaml`)
//! 加载完成后调用一次;此前的配置加载过程不发日志(日志系统尚未初始化),
//! 配置加载完成后由 `main` 用 `info!` 补报"已加载网关启动配置文件"。

use std::io::IsTerminal;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_log::LogTracer;
use tracing_subscriber::fmt::writer::{BoxMakeWriter, Tee};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt, reload};

use galax_model::logging::{
    AccessLogFormat, AnsiMode, ConsoleConfig, ConsoleTarget, FileLogConfig, LogConfig, LogFormat,
    LogRotation,
};

/// 保持后台异步写日志 worker 线程存活的 guard 句柄集合。
static LOG_GUARDS: Mutex<Vec<WorkerGuard>> = Mutex::new(Vec::new());
/// 运行期动态调整全局日志过滤器的重载句柄。
type LogFilterUpdater = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;
static LOG_FILTER_UPDATER: OnceLock<LogFilterUpdater> = OnceLock::new();

/// 在运行期热更新全局日志过滤级别（如 `"debug"`、`"galax=debug,info"`）。
pub fn update_log_level(level: &str) -> Result<()> {
    let updater = LOG_FILTER_UPDATER
        .get()
        .context("日志过滤器热更新句柄尚未初始化")?;
    updater(level)
}

/// 构建并安装全局 tracing subscriber。
pub fn init_logger(config: &LogConfig) -> Result<()> {
    // 1. 过滤器:配置 level > RUST_LOG 环境变量 > 内置默认 "info"
    let filter = build_filter(&config.level)?;
    crate::access_log::set_access_log_query_policy(config.access_log.query);

    // 2. LogTracer:桥接 `log` facade(Pingora 与现有代码均用 `log::` 宏),
    //    并根据 EnvFilter 最大活跃级别同步收紧 `log::max_level()`。
    //
    // # 设计原理（Why）
    // `LogTracer::init()` 默认将 `log::max_level()` 设为全局 `Trace`，导致 Pingora 等外部库
    // 在热路径上的每一条 `log::debug!` / `log::trace!` 都会穿透到 `tracing_subscriber::enabled`
    // 消耗 ~4%–5% CPU；按过滤器的 `max_level_hint()` 同步设置 `log::max_level()`（并在热更新时
    // 联动刷新）可使低于阈值的 `log` 宏在单个整型比较处 O(1) 内联短路。
    let initial_log_max = env_filter_to_log_max(&filter);
    LogTracer::init_with_filter(initial_log_max)
        .context("安装 LogTracer 失败(可能已被重复安装)")?;

    // 3. 公共格式选项
    let ansi = if config.file.enabled {
        false
    } else {
        compute_ansi(config)
    };
    let show_target = config.show_target;
    let show_thread = config.show_thread;
    let ts_enabled = config.timestamp.enabled;

    // 4. 主日志目标过滤器:若未开启 access_log 的 console 输出，则主日志系统过滤掉 target 为 "access" 的消息
    let access_console_enabled = config.access_log.enabled && config.access_log.console;
    let main_target_filter = tracing_subscriber::filter::filter_fn(move |meta| {
        if meta.target() == "access" {
            access_console_enabled
        } else {
            true
        }
    });

    let (main_writer, main_guard) = build_writer(config)?;
    if let Some(guard) = main_guard
        && let Ok(mut guards) = LOG_GUARDS.lock()
    {
        guards.push(guard);
    }

    // 5. 独立访问日志（Access Log）Layer 构建:
    // 当 access_log.enabled 为 true 且配置了独立 path 时，自动挂载一个专门监听 target: "access" 的 Layer
    let (access_layer, access_guard) = if config.access_log.enabled
        && !config.access_log.path.is_empty()
    {
        let appender = build_file_writer_with_path(&config.access_log.path, &config.file)?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        let access_filter = tracing_subscriber::filter::filter_fn(|meta| meta.target() == "access");

        match config.access_log.format {
            AccessLogFormat::Text => {
                let layer = fmt::layer()
                    .with_writer(non_blocking)
                    .with_ansi(false)
                    .with_target(false)
                    .with_filter(access_filter);
                (Some(layer.boxed()), Some(guard))
            }
            AccessLogFormat::Json => {
                let layer = fmt::layer()
                    .with_writer(non_blocking)
                    .json()
                    .with_filter(access_filter);
                (Some(layer.boxed()), Some(guard))
            }
        }
    } else {
        (None, None)
    };

    if let Some(guard) = access_guard
        && let Ok(mut guards) = LOG_GUARDS.lock()
    {
        guards.push(guard);
    }

    // 6. 构造主系统日志 Layer
    macro_rules! build_main_layer {
        ($($tail:ident()),*) => {{
            let base = fmt::layer()
                .with_writer(main_writer)
                .with_ansi(ansi)
                .with_target(show_target)
                .with_thread_ids(show_thread)
                .with_thread_names(show_thread)
                $(.$tail())*;
            if ts_enabled {
                base.boxed()
            } else {
                base.without_time().boxed()
            }
        }};
    }
    let main_layer = match config.format {
        LogFormat::Full => build_main_layer!(),
        LogFormat::Compact => build_main_layer!(compact()),
        LogFormat::Pretty => build_main_layer!(pretty()),
        LogFormat::Json => build_main_layer!(json()),
    };

    let main_layer_filtered = main_layer.with_filter(main_target_filter);

    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let _ = LOG_FILTER_UPDATER.set(Box::new(move |new_level: &str| {
        let new_filter = EnvFilter::try_new(new_level)
            .with_context(|| format!("解析热更新 log.level 过滤器失败: {}", new_level))?;
        let next_log_max = env_filter_to_log_max(&new_filter);
        reload_handle
            .reload(new_filter)
            .map_err(|e| anyhow::anyhow!("重载日志过滤器失败: {:?}", e))?;
        log::set_max_level(next_log_max);
        Ok(())
    }));

    // 7. 安装全局 Subscriber
    let subscriber = tracing_subscriber::registry()
        .with(filter_layer)
        .with(main_layer_filtered)
        .with(access_layer);

    tracing::subscriber::set_global_default(subscriber)
        .context("安装全局 tracing subscriber 失败(可能已被重复安装)")?;

    Ok(())
}

/// 构建级别过滤器。
///
/// 优先级:显式 `level` > `RUST_LOG` 环境变量 > 内置默认 `"info"`。
fn build_filter(level: &Option<String>) -> Result<EnvFilter> {
    Ok(match level {
        Some(lv) => {
            EnvFilter::try_new(lv).with_context(|| format!("解析 log.level 过滤器失败: {}", lv))?
        }
        None => EnvFilter::try_from_env("RUST_LOG")
            .unwrap_or_else(|_| EnvFilter::try_new("info").expect("内置默认过滤器 \"info\" 合法")),
    })
}

/// 将 [`EnvFilter`] 的全局最大放行级别映射为 `log::LevelFilter`。
///
/// 当存在动态字段过滤等未知提示（`None`）时保守回落到 `Trace`，确保不丢失任何热路径或条件日志。
fn env_filter_to_log_max(filter: &EnvFilter) -> log::LevelFilter {
    match filter.max_level_hint() {
        Some(LevelFilter::OFF) => log::LevelFilter::Off,
        Some(LevelFilter::ERROR) => log::LevelFilter::Error,
        Some(LevelFilter::WARN) => log::LevelFilter::Warn,
        Some(LevelFilter::INFO) => log::LevelFilter::Info,
        Some(LevelFilter::DEBUG) => log::LevelFilter::Debug,
        Some(LevelFilter::TRACE) | None => log::LevelFilter::Trace,
    }
}

/// 按 ansi 配置与 console 目标计算是否启用 ANSI 颜色(仅 console-only 场景调用)。
///
/// `Auto` 在 console 对应输出流为终端时启用,否则关闭。
/// file 启用时的颜色抑制由调用方([`init_logger`])处理,不在此函数内。
fn compute_ansi(config: &LogConfig) -> bool {
    match config.ansi {
        AnsiMode::Never => false,
        AnsiMode::Always => true,
        AnsiMode::Auto => match config.console.target {
            ConsoleTarget::Stdout => std::io::stdout().is_terminal(),
            ConsoleTarget::Stderr => std::io::stderr().is_terminal(),
        },
    }
}

/// 按配置构建日志输出 writer。
///
/// 根据 file / console 的启用状态组合 writer，并在启用文件输出时通过
/// `tracing_appender::non_blocking` 卸载磁盘 I/O，避免同步抢锁阻塞 Pingora 工作线程。
fn build_writer(config: &LogConfig) -> Result<(BoxMakeWriter, Option<WorkerGuard>)> {
    match (config.file.enabled, config.console.enabled) {
        (true, true) => {
            let file_w = build_file_writer(&config.file)?;
            let (non_blocking, guard) = tracing_appender::non_blocking(file_w);
            let console_w = build_console_writer(&config.console);
            Ok((
                BoxMakeWriter::new(Tee::new(non_blocking, console_w)),
                Some(guard),
            ))
        }
        (true, false) => {
            let file_w = build_file_writer(&config.file)?;
            let (non_blocking, guard) = tracing_appender::non_blocking(file_w);
            Ok((BoxMakeWriter::new(non_blocking), Some(guard)))
        }
        (false, true) => Ok((build_console_writer(&config.console), None)),
        (false, false) => {
            bail!("file 与 console 不能同时关闭,至少需开启一个日志输出目标")
        }
    }
}

/// 构建文件日志 appender(含目录创建与文件名拆分)。
fn build_file_writer(
    file: &FileLogConfig,
) -> Result<tracing_appender::rolling::RollingFileAppender> {
    build_file_writer_with_path(&file.path, file)
}

/// 指定自定义路径构建文件日志 appender（继承主日志的 rotation 和 max_files）。
fn build_file_writer_with_path(
    path_str: &str,
    main_file: &FileLogConfig,
) -> Result<tracing_appender::rolling::RollingFileAppender> {
    let rotation = match main_file.rotation {
        LogRotation::Never => tracing_appender::rolling::Rotation::NEVER,
        LogRotation::Hourly => tracing_appender::rolling::Rotation::HOURLY,
        LogRotation::Daily => tracing_appender::rolling::Rotation::DAILY,
    };
    let path = std::path::Path::new(path_str);
    // 父目录:为空(如 "access.log")时回落到当前目录 "."
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(directory)
        .with_context(|| format!("创建日志目录失败: {}", directory.display()))?;
    // 文件名拆分为 prefix + suffix(均不含点)
    let prefix = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "access".to_string());
    let suffix = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut builder = tracing_appender::rolling::Builder::new()
        .rotation(rotation)
        .filename_prefix(prefix)
        .filename_suffix(suffix);

    let max_files = if main_file.max_files > 0 {
        main_file.max_files
    } else {
        30
    };
    builder = builder.max_log_files(max_files);

    let appender = builder
        .build(directory)
        .with_context(|| format!("创建日志文件 appender 失败: {}", path_str))?;
    Ok(appender)
}

/// 构建终端日志 writer(stdout / stderr)。
fn build_console_writer(console: &ConsoleConfig) -> BoxMakeWriter {
    match console.target {
        ConsoleTarget::Stdout => BoxMakeWriter::new(std::io::stdout),
        ConsoleTarget::Stderr => BoxMakeWriter::new(std::io::stderr),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_env_filter_to_log_max_tracks_highest_enabled_level() {
        let warn = EnvFilter::try_new("warn,nacos_sdk=error,tracing=warn").unwrap();
        assert_eq!(env_filter_to_log_max(&warn), log::LevelFilter::Warn);

        let info = EnvFilter::try_new("info").unwrap();
        assert_eq!(env_filter_to_log_max(&info), log::LevelFilter::Info);

        let mixed = EnvFilter::try_new("warn,galax_core=debug").unwrap();
        assert_eq!(env_filter_to_log_max(&mixed), log::LevelFilter::Debug);

        let off = EnvFilter::try_new("off").unwrap();
        assert_eq!(env_filter_to_log_max(&off), log::LevelFilter::Off);
    }
}
