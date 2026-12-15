#[cfg(feature = "console")]
mod console_support;
mod logging;
mod node_heartbeat;
mod observability;
mod runtime_info;

use anyhow::{Context, Result};
use log::info;
use pingora::server::configuration::ServerConf;
use std::ffi::OsString;
use std::sync::Arc;

use pingora::apps::http_app::HttpServer;
use pingora::proxy::http_proxy_service_with_name;
use pingora::server::Server;
use pingora::server::configuration::Opt;
use pingora::services::listening::Service;

use galax_config::{ConfigStoreHandle, GatewayConfig};
use galax_console_contracts::{NodeHeartbeat, SystemInfo};
use galax_core::{ControlPlaneConfig, ControlPlaneService, Gateway};
use galax_lb::LoadBalancerRegistry;
use galax_model::RuntimeConfig;

/// 构建网关代理服务(包含 HTTP/HTTPS 双协议监听配置),注册到 Pingora 服务器。
fn setup_gateway_proxy(
    server: &mut Server,
    gateway: &Arc<Gateway>,
    config: &GatewayConfig,
) -> Result<()> {
    let mut svc = http_proxy_service_with_name(
        &server.configuration,
        gateway.proxy_engine(),
        "GalaxGatewayProxyService",
    );

    if config.http.enabled {
        let addr = format!("0.0.0.0:{}", config.http.port);
        svc.add_tcp(&addr);
        info!("已启用 HTTP 监听: {}", addr);
    }
    if config.tls.enabled {
        let addr = format!("0.0.0.0:{}", config.tls.port);
        let acceptor = gateway.tls_acceptor();
        let callbacks: pingora::listeners::TlsAcceptCallbacks = Box::new(acceptor);
        let mut settings = pingora::listeners::tls::TlsSettings::with_callbacks(callbacks)?;
        if config.tls.enable_h2 {
            settings.enable_h2();
        }
        svc.add_tls_with_settings(&addr, None, settings);
        info!("已启用 HTTPS 监听: {}", addr);
    }

    server.add_service(svc);
    Ok(())
}

/// 组装可观测性、控制台等后台服务时共享的运行时上下文。
struct RuntimeServiceContext<'a> {
    server: &'a mut Server,
    gateway: &'a Arc<Gateway>,
    config_store_handle: &'a ConfigStoreHandle,
    config: &'a GatewayConfig,
    system_info: &'a SystemInfo,
    node_token: &'a str,
}

/// 构建可观测性服务(health / metrics),仅在 config.observability.enabled 时生效。
fn setup_observability(ctx: RuntimeServiceContext<'_>) -> Result<()> {
    if !ctx.config.observability.enabled {
        return Ok(());
    }
    let app = HttpServer::new_app(observability::ObservabilityApp::new(
        ctx.gateway.clone(),
        ctx.config_store_handle.clone(),
        &ctx.config.observability,
        observability::ObservabilityRuntimeInfo {
            system_info: ctx.system_info.clone(),
            node_token: ctx.node_token.to_string(),
        },
    ));
    let mut svc = Service::new("Observability".to_string(), app);
    // 健康/指标接口低并发,用 background_threads(避免全局 pingora.threads=4 放大)
    svc.threads = Some(ctx.config.background_threads);
    let addr = format!("0.0.0.0:{}", ctx.config.observability.port);
    svc.add_tcp(&addr);
    ctx.server.add_service(svc);
    info!(
        "已启用可观测性管理: {} (/live /ready /health /metrics)",
        addr
    );
    Ok(())
}

/// 构建嵌入式控制台服务，仅在 config.console.enabled 时生效。
#[cfg(feature = "console-embedded")]
fn setup_console(ctx: RuntimeServiceContext<'_>) -> Result<()> {
    if !ctx.config.console.enabled {
        return Ok(());
    }
    let database = ctx
        .config
        .console
        .database
        .clone()
        .context("启用控制台时必须配置 console.database")?;
    let svc =
        galax_console_embedded::ConsoleService::new(galax_console_embedded::ConsoleServiceConfig {
            runtime: ctx.gateway.clone(),
            config_store_handle: ctx.config_store_handle.clone(),
            shutdown_token: ctx.gateway.shutdown_token(),
            system_info: ctx.system_info.clone(),
            database,
            node_token: ctx.node_token.to_string(),
            plugin_catalog: Arc::new(console_support::GatewayPluginCatalog),
            jwt_secret: ctx.config.console.jwt_secret.expose_secret().to_string(),
            tls_cert: ctx.config.console.tls_cert.clone(),
            tls_key: ctx.config.console.tls_key.clone(),
            background_threads: ctx.config.background_threads,
        });
    ctx.server.add_service(svc);
    Ok(())
}

/// 未启用内嵌控制台特性时，若配置要求启用控制台则启动期快速失败。
#[cfg(not(feature = "console-embedded"))]
fn setup_console(ctx: RuntimeServiceContext<'_>) -> Result<()> {
    if ctx.config.console.enabled {
        anyhow::bail!(
            "配置启用了嵌入式控制台（console.enabled=true），但当前 galax 构建未启用 console-embedded 特性"
        );
    }
    Ok(())
}

/// 构建独立控制台模式的节点注册心跳服务。
fn setup_node_heartbeat(ctx: RuntimeServiceContext<'_>) -> Result<()> {
    let Some(console_url) = ctx.config.console.url.clone() else {
        return Ok(());
    };
    if ctx.node_token.is_empty() {
        anyhow::bail!("配置 console.url 时必须配置 console.token");
    }
    let (_, service_port) = ctx.system_info.gateway_listen_info();
    let heartbeat = NodeHeartbeat {
        ip: String::new(),
        service_port,
        observability_port: ctx.system_info.observability.port,
        version: ctx.system_info.version.clone(),
        started_at: ctx.system_info.started_at_ms,
        metadata: String::new(),
    };
    let svc = node_heartbeat::NodeHeartbeatService::new(
        heartbeat,
        console_url,
        ctx.node_token.to_string(),
        ctx.gateway.shutdown_token(),
        ctx.config.background_threads,
    );
    ctx.server.add_service(svc);
    Ok(())
}

/// 组装 Pingora 服务器:消费 `pingora` 段配置创建并 bootstrap 服务器,随后挂载代理、
/// 后台、可观测性与控制台四类服务。
///
/// 接收 `config` 的所有权,在其内部完成系统信息快照构造、`pingora` 段 take 与各 setup
/// 对其余字段的只读借用。`take` 削弱 config 的范围与"from_config 须先于 take"的时序
/// 约束均收敛于此,`main` 主体不再接触半残 config、也不再推理调用顺序。
/// 预绑定检查:pingora 的监听绑定失败发生在 listener 服务 `start_service` 内部
/// (未被 await 的 tokio task 中 `expect` panic,被运行时吞掉),网关会继续
/// `run_forever`,表现为「/ready 200 但数据面零连接」。此处对每个将被 pingora
/// 绑定的端口先 bind-and-drop 探测一次,AddrInUse 等绑定错误在启动期即 fail-fast。
/// 检查与实际绑定之间的竞态窗口(端口恰在探测后被占用)属固有残余,不影响
/// 「启动时端口已占用」这一主要场景的拦截。
fn preflight_bind_check(config: &GatewayConfig) -> Result<()> {
    let mut listeners: Vec<(&str, u16)> = Vec::new();
    if config.http.enabled {
        listeners.push(("HTTP", config.http.port));
    }
    if config.tls.enabled {
        listeners.push(("TLS", config.tls.port));
    }
    if config.observability.enabled {
        listeners.push(("可观测性", config.observability.port));
    }
    #[cfg(feature = "console-embedded")]
    if config.console.enabled {
        listeners.push(("控制台", config.console.port));
    }
    for (label, port) in listeners {
        let addr = format!("0.0.0.0:{port}");
        // bind 成功即 drop:仅作可用性探测,实际监听由 pingora 接管
        std::net::TcpListener::bind(&addr).map_err(|e| {
            anyhow::anyhow!("{label} 监听端口 {port} 绑定失败: {e};请确认端口未被占用后重试")
        })?;
    }
    Ok(())
}

pub fn assemble_server(
    opt: Opt,
    mut config: GatewayConfig,
    config_path: String,
    gateway: &Arc<Gateway>,
    lb_registry: &Arc<LoadBalancerRegistry>,
    config_store_handle: &ConfigStoreHandle,
) -> Result<Server> {
    // 控制台系统信息:须在下方 take 之前调用,以读取 Pingora 工作线程数。
    let system_info = runtime_info::build_system_info(
        &config,
        env!("CARGO_PKG_VERSION").to_string(),
        env!("BUILD_PROFILE").to_string(),
    );
    let node_token = config.console.token.expose_secret().to_string();
    // 透传 pingora 段配置;take 仅掏空 pingora 字段,其余字段在下方各 setup 中继续借用。
    let pingora_conf = match config.pingora.take() {
        Some(val) => {
            yaml_serde::from_value::<ServerConf>(val).context("解析 pingora 配置段失败")?
        }
        None => ServerConf::default(),
    };
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    // 先于 bootstrap 预绑定探测:端口被占用时在此 fail-fast,而非被 pingora 静默吞掉。
    preflight_bind_check(&config)?;
    server.bootstrap();

    setup_gateway_proxy(&mut server, gateway, &config)?;
    // 注册统一控制面后台服务（整合动态配置、路由自发现、健康检查、MCP 刷新）
    server.add_service(ControlPlaneService::new(
        gateway.clone(),
        lb_registry.clone(),
        config_store_handle.clone(),
        ControlPlaneConfig {
            startup_config_path: config_path,
            initial_timeout: config.timeout.clone(),
            initial_log_level: config.log.level.clone(),
            dynamic_config: config.dynamic_config.clone(),
            startup_discovery: config.discovery.clone(),
            dynamic_route: config.dynamic_route,
            background_threads: config.background_threads,
            update_log_level: std::sync::Arc::new(logging::update_log_level),
        },
    ));

    setup_observability(RuntimeServiceContext {
        server: &mut server,
        gateway,
        config_store_handle,
        config: &config,
        system_info: &system_info,
        node_token: &node_token,
    })?;
    setup_node_heartbeat(RuntimeServiceContext {
        server: &mut server,
        gateway,
        config_store_handle,
        config: &config,
        system_info: &system_info,
        node_token: &node_token,
    })?;
    setup_console(RuntimeServiceContext {
        server: &mut server,
        gateway,
        config_store_handle,
        config: &config,
        system_info: &system_info,
        node_token: &node_token,
    })?;
    Ok(server)
}

/// 解析命令行参数并启动网关；`galax console ...` 以独立控制台模式启动。
///
/// # Errors
/// 启动配置加载、日志初始化、网关构建或 Pingora 服务组装失败时返回错误。
pub fn run() -> Result<()> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if args.get(1).and_then(|arg| arg.to_str()) == Some("console") {
        args.remove(1);
        return run_console_only(args);
    }
    run_with_opt(Opt::parse_args())
}

/// 以独立控制台进程启动（不启动网关数据面代理监听）。
#[cfg(feature = "console")]
fn run_console_only(args: Vec<OsString>) -> Result<()> {
    let opt = Opt::parse_from_args(args);
    let config_path = opt
        .conf
        .clone()
        .unwrap_or_else(|| "gateway.yaml".to_string());
    let config = GatewayConfig::load_from_path(&config_path)?;
    logging::init_logger(&config.log)?;
    for warning in config.collect_security_warnings() {
        log::warn!("{}", warning);
    }
    if !config.console.enabled {
        anyhow::bail!("独立控制台模式要求设置 console.enabled=true");
    }
    if !config.console.standalone {
        log::warn!("未设置 console.standalone=true，仍按独立控制台模式启动（不启动数据面监听）");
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
        let server = galax_console_server::run_standalone_console(
            galax_console_server::StandaloneConsoleConfig {
                config_store,
                console: console_config,
                node_token,
                plugin_catalog: Arc::new(console_support::GatewayPluginCatalog),
                system_info,
                shutdown_token: shutdown_token.clone(),
            },
        );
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
#[cfg(not(feature = "console"))]
fn run_console_only(_args: Vec<OsString>) -> Result<()> {
    anyhow::bail!("当前 galax 构建未启用 console 特性，不支持独立控制台模式")
}

/// 使用指定 Pingora 命令行参数启动网关，供集成测试和嵌入场景复用。
///
/// # Errors
/// 启动配置加载、日志初始化、网关构建或 Pingora 服务组装失败时返回错误。
pub fn run_with_opt(opt: Opt) -> Result<()> {
    // 1. 加载静态启动配置,并据此初始化日志子系统。
    //    日志子系统尚未初始化(其配置正由本步加载),配置加载完成后由下方 info! 补报。
    let config_path = opt
        .conf
        .clone()
        .unwrap_or_else(|| "gateway.yaml".to_string());
    let config = GatewayConfig::load_from_path(&config_path)?;
    //    按 config.log 构建 tracing subscriber,经 LogTracer 桥接 `log` facade
    //    (Pingora 与现有代码的 `log::` 宏统一接入,同一套 filter)。全局 subscriber 仅可安装一次。
    logging::init_logger(&config.log)?;

    for warning in config.collect_security_warnings() {
        log::warn!("{}", warning);
    }

    info!("已加载启动配置文件: {}", config_path);
    info!("正在初始化 Galax 网关引擎...");

    // 2. 构建负载均衡器注册表:初始策略为空(discovery_client 由后台服务延迟注入,
    //    策略由 ConfigStoreService 加载初始配置后经 apply_policies 热切换)。
    let lb_registry = Arc::new(LoadBalancerRegistry::default());
    let config_store_handle = ConfigStoreHandle::default();

    // 3. 初始化网关引擎:以空配置启动。ConfigStoreService apply 初始配置后开始接受流量。
    let default_cert_paths = if config.tls.enabled {
        Some((config.tls.cert.clone(), config.tls.key.clone()))
    } else {
        None
    };

    let gateway = Arc::new(Gateway::new(
        lb_registry.clone(),
        RuntimeConfig::default(),
        config.timeout.clone(),
        default_cert_paths,
    )?);

    // 4. 组装 Pingora 服务器:移交 config 所有权,内部完成系统信息构造、pingora 段消费
    //    与全部服务挂载;时序约束收敛于 assemble_server 内。
    let server = assemble_server(
        opt,
        config,
        config_path,
        &gateway,
        &lb_registry,
        &config_store_handle,
    )?;

    info!("Galax 网关服务就绪");
    server.run_forever();
}
