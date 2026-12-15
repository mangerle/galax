//! 独立控制台运行模式入口（`galax console`）。
//!
//! 仅启动管理服务端与节点聚合视图，不启动 Pingora 数据面代理监听；
//! 该模式依赖 `console` 特性，未启用时在启动期明确报错。

use anyhow::Result;
use std::ffi::OsString;

#[cfg(feature = "console")]
use std::sync::Arc;

#[cfg(feature = "console")]
use anyhow::Context;
#[cfg(feature = "console")]
use log::{info, warn};
#[cfg(feature = "console")]
use pingora::server::configuration::Opt;

#[cfg(feature = "console")]
use galax_config::GatewayConfig;
#[cfg(feature = "console")]
use galax_console_server::{StandaloneConsoleConfig, run_standalone_console};

#[cfg(feature = "console")]
use crate::console_support::GatewayPluginCatalog;
#[cfg(feature = "console")]
use crate::logging;
#[cfg(feature = "console")]
use crate::runtime_info;

/// 以独立控制台进程启动（不启动网关数据面代理监听）。
///
/// # Errors
/// 配置加载、日志初始化、配置仓库构建或控制台服务运行失败时返回错误。
#[cfg(feature = "console")]
pub(crate) fn run_console_only(args: Vec<OsString>) -> Result<()> {
    let opt = Opt::parse_from_args(args);
    let config_path = opt
        .conf
        .clone()
        .unwrap_or_else(|| "gateway.yaml".to_string());
    let config = GatewayConfig::load_from_path(&config_path)?;
    logging::init_logger(&config.log)?;
    for warning in config.collect_security_warnings() {
        warn!("{}", warning);
    }
    if !config.console.enabled {
        anyhow::bail!("独立控制台模式要求设置 console.enabled=true");
    }
    if !config.console.standalone {
        warn!("未设置 console.standalone=true，仍按独立控制台模式启动（不启动数据面监听）");
    }
    info!("已加载独立控制台启动配置文件: {}", config_path);

    let system_info = runtime_info::build_system_info(
        &config,
        env!("CARGO_PKG_VERSION").to_string(),
        env!("BUILD_PROFILE").to_string(),
    );
    let dynamic_config = config.dynamic_config.clone();
    let console_config = config.console.clone();
    let node_token = config.console.token.expose_secret().to_string();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建独立控制台 Tokio 运行时失败")?;
    runtime.block_on(async move {
        let config_store = dynamic_config
            .build()
            .await
            .map_err(anyhow::Error::from)
            .context("构建动态配置仓库失败")?;
        let shutdown_token = tokio_util::sync::CancellationToken::new();
        let server = run_standalone_console(StandaloneConsoleConfig {
            config_store,
            console: console_config,
            node_token,
            plugin_catalog: Arc::new(GatewayPluginCatalog),
            system_info,
            shutdown_token: shutdown_token.clone(),
        });
        tokio::pin!(server);
        info!("Galax 独立控制台服务就绪");
        tokio::select! {
            result = &mut server => result.map_err(|error| anyhow::anyhow!("独立控制台运行失败: {error}")),
            _ = tokio::signal::ctrl_c() => {
                log::info!("收到退出信号，正在优雅停止独立控制台...");
                shutdown_token.cancel();
                server.await.map_err(|error| anyhow::anyhow!("独立控制台停止失败: {error}"))
            }
        }
    })
}

/// 未启用 console 特性时明确拒绝独立控制台子命令。
///
/// # Errors
/// 始终返回不支持独立控制台模式的错误。
#[cfg(not(feature = "console"))]
pub(crate) fn run_console_only(_args: Vec<OsString>) -> Result<()> {
    anyhow::bail!("当前 galax 构建未启用 console 特性，不支持独立控制台模式")
}
