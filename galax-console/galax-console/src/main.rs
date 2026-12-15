//! Galax 独立管理端二进制入口。
//!
//! 仅运行管理端核心服务（配置管理、账号权限、审计、节点注册与静态前端托管），
//! 不启动 Pingora 数据面代理；动态配置仓库由配置文件构造后注入管理端。

use std::ffi::OsString;

use anyhow::{Context, Result};
use log::{info, warn};

use galax_common::{logging, runtime_info::build_system_info};
use galax_config::GatewayConfig;
use galax_console::{StandaloneConsoleConfig, run_standalone_console};

fn main() -> Result<()> {
    let config_path = parse_config_path(std::env::args_os().skip(1))?;
    let config = GatewayConfig::load_from_path(&config_path)?;
    logging::init_logger(&config.log)?;
    for warning in config.collect_security_warnings() {
        warn!("{warning}");
    }
    if !config.console.enabled {
        anyhow::bail!("独立管理端模式要求设置 console.enabled=true");
    }
    if !config.console.standalone {
        warn!("未设置 console.standalone=true，仍按独立管理端模式启动（不启动数据面监听）");
    }
    if config.console.token.is_empty() {
        anyhow::bail!("独立管理端必须配置 console.token（节点内部接口与心跳鉴权令牌）");
    }
    info!("已加载独立管理端启动配置文件: {config_path}");

    let system_info = build_system_info(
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
        .context("创建独立管理端 Tokio 运行时失败")?;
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
            system_info,
            shutdown_token: shutdown_token.clone(),
        });
        tokio::pin!(server);
        info!("Galax 独立管理端服务就绪");
        tokio::select! {
            result = &mut server => result.map_err(|error| anyhow::anyhow!("独立管理端运行失败: {error}")),
            _ = tokio::signal::ctrl_c() => {
                log::info!("收到退出信号，正在优雅停止独立管理端...");
                shutdown_token.cancel();
                server.await.map_err(|error| anyhow::anyhow!("独立管理端停止失败: {error}"))
            }
        }
    })
}

/// 解析 `-c` / `--conf` 配置文件参数，默认读取当前目录的 `gateway.yaml`。
fn parse_config_path(mut args: impl Iterator<Item = OsString>) -> Result<String> {
    let mut config_path: Option<String> = None;
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            anyhow::bail!("命令行参数不是合法 UTF-8");
        };
        if text == "-c" || text == "--conf" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("参数 {text} 缺少配置文件路径"))?;
            config_path = Some(
                value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("配置文件路径不是合法 UTF-8"))?,
            );
        } else if let Some(value) = text
            .strip_prefix("--conf=")
            .or_else(|| text.strip_prefix("-c="))
        {
            if value.trim().is_empty() {
                anyhow::bail!("参数 {text} 的配置文件路径不能为空");
            }
            config_path = Some(value.to_string());
        } else if text == "-h" || text == "--help" {
            println!("用法: galax-console [-c <console.yaml>]");
            std::process::exit(0);
        } else {
            anyhow::bail!("未知命令行参数: {text}");
        }
    }
    Ok(config_path.unwrap_or_else(|| "gateway.yaml".to_string()))
}
