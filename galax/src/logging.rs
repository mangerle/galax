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

use anyhow::{Context, Result, bail};
use tracing_log::LogTracer;
use tracing_subscriber::fmt::writer::{BoxMakeWriter, Tee};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

use galax_config::{
    AnsiMode, ConsoleConfig, ConsoleTarget, FileLogConfig, LogConfig, LogFormat, LogRotation,
};

/// 构建并安装全局 tracing subscriber:registry + EnvFilter + fmt::Layer。
///
/// 通过宏统一 8 种 `format × timestamp` 组合下的样板代码,避免重复书写
/// `with_writer / with_ansi / with_target / ...` 链。
macro_rules! install_subscriber {
    ($config:expr, $filter:expr, $ansi:expr, $show_target:expr, $show_thread:expr $(, $mod_:ident)*) => {{
        let subscriber = tracing_subscriber::registry()
            .with($filter)
            .with(
                fmt::Layer::default()
                    .with_writer(build_writer($config)?)
                    .with_ansi($ansi)
                    .with_target($show_target)
                    .with_thread_ids($show_thread)
                    .with_thread_names($show_thread)
                    $(.$mod_())*
            );
        tracing::subscriber::set_global_default(subscriber)
            .context("安装全局 tracing subscriber 失败(可能已被重复安装)")?;
    }};
}

/// 按配置构建并安装全局 tracing subscriber。
///
/// 一次性应用全部日志配置项(level/format/target/file/timestamp/ansi 等)。
/// 调用时机:启动配置(`gateway.yaml`)加载完成之后、业务初始化之前。
///
/// 全局 subscriber 与 LogTracer 均只能安装一次,重复调用会返回错误。
pub fn init_logger(config: &LogConfig) -> Result<()> {
    // 1. 过滤器:配置 level > RUST_LOG 环境变量 > 内置默认 "info"
    let filter = build_filter(&config.level)?;

    // 2. LogTracer:桥接 `log` facade(Pingora 与现有代码均用 `log::` 宏),
    //    使其与 `tracing::` 宏统一走下方的 subscriber 与 filter。
    LogTracer::init().context("安装 LogTracer 失败(可能已被重复安装)")?;

    // 3. 公共格式选项
    //    file 输出不应带 ANSI 颜色码(文件中是乱码);Tee 统一一个 fmt layer,
    //    故 file 启用时 console 也随之无颜色。仅 console-only 时按 ansi 配置着色。
    let ansi = if config.file.enabled {
        false
    } else {
        compute_ansi(config)
    };
    let show_target = config.show_target;
    let show_thread = config.show_thread;
    let ts_enabled = config.timestamp.enabled;

    // 4. 按 format × timestamp 组合构建并安装 subscriber
    //    (8 种具体类型,由宏统一样板;运行时仅命中一个分支)
    match (config.format, ts_enabled) {
        (LogFormat::Full, true) => {
            install_subscriber!(config, filter.clone(), ansi, show_target, show_thread)
        }
        (LogFormat::Full, false) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            without_time
        ),
        (LogFormat::Compact, true) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            compact
        ),
        (LogFormat::Compact, false) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            compact,
            without_time
        ),
        (LogFormat::Pretty, true) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            pretty
        ),
        (LogFormat::Pretty, false) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            pretty,
            without_time
        ),
        (LogFormat::Json, true) => {
            install_subscriber!(config, filter.clone(), ansi, show_target, show_thread, json)
        }
        (LogFormat::Json, false) => install_subscriber!(
            config,
            filter.clone(),
            ansi,
            show_target,
            show_thread,
            json,
            without_time
        ),
    }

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
/// 根据 file / console 的启用状态组合 writer:
/// - 两者都开:用 [`Tee`] 合并,文件与终端双写;
/// - 仅 file:文件 writer;
/// - 仅 console:终端 writer;
/// - 都关:返回错误(至少需开启一个输出目标)。
///
/// 用 `BoxMakeWriter` 类型擦除,统一异构 writer 类型。
fn build_writer(config: &LogConfig) -> Result<BoxMakeWriter> {
    match (config.file.enabled, config.console.enabled) {
        (true, true) => {
            let file_w = build_file_writer(&config.file)?;
            let console_w = build_console_writer(&config.console);
            Ok(BoxMakeWriter::new(Tee::new(file_w, console_w)))
        }
        (true, false) => Ok(BoxMakeWriter::new(build_file_writer(&config.file)?)),
        (false, true) => Ok(build_console_writer(&config.console)),
        (false, false) => {
            bail!("file 与 console 不能同时关闭,至少需开启一个日志输出目标")
        }
    }
}

/// 构建文件日志 appender(含目录创建与文件名拆分)。
fn build_file_writer(
    file: &FileLogConfig,
) -> Result<tracing_appender::rolling::RollingFileAppender> {
    let rotation = match file.rotation {
        LogRotation::Never => tracing_appender::rolling::Rotation::NEVER,
        LogRotation::Hourly => tracing_appender::rolling::Rotation::HOURLY,
        LogRotation::Daily => tracing_appender::rolling::Rotation::DAILY,
    };
    let path = std::path::Path::new(&file.path);
    // 父目录:为空(如 "galax.log")时回落到当前目录 "."
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(directory)
        .with_context(|| format!("创建日志目录失败: {}", directory.display()))?;
    // 文件名拆分为 prefix + suffix(均不含点),tracing-appender 自动在
    // prefix、日期、suffix 之间插入 ".",生成如 galax.2026-07-04.log。
    let prefix = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "galax".to_string());
    let suffix = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut builder = tracing_appender::rolling::Builder::new()
        .rotation(rotation)
        .filename_prefix(prefix)
        .filename_suffix(suffix);

    if file.max_files > 0 {
        builder = builder.max_log_files(file.max_files);
    }

    let appender = builder
        .build(directory)
        .with_context(|| format!("创建日志文件 appender 失败: {}", file.path))?;
    Ok(appender)
}

/// 构建终端日志 writer(stdout / stderr)。
fn build_console_writer(console: &ConsoleConfig) -> BoxMakeWriter {
    match console.target {
        ConsoleTarget::Stdout => BoxMakeWriter::new(std::io::stdout),
        ConsoleTarget::Stderr => BoxMakeWriter::new(std::io::stderr),
    }
}
