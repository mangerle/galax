mod config_source;
mod dynamic_route;
mod health_check;
mod logging;
mod observability;

use anyhow::Result;
use log::info;
use std::sync::Arc;

use pingora::apps::http_app::HttpServer;
use pingora::proxy::http_proxy_service_with_name;
use pingora::server::Server;
use pingora::server::configuration::Opt;
use pingora::services::listening::Service;

use config_source::ConfigSourceService;
use dynamic_route::DynamicRouteDiscoveryService;
use galax_config::{DynamicConfig, GatewayConfig};
use galax_core::Gateway;
use galax_lb::LoadBalancerRegistry;

#[cfg(not(target_env = "msvc"))]
use mimalloc::MiMalloc;

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// 构建网关代理服务(包含 HTTP/HTTPS 双协议监听配置),注册到 Pingora 服务器。
fn setup_gateway_proxy(
    server: &mut Server,
    gateway: &Arc<Gateway>,
    config: &GatewayConfig,
) -> Result<()> {
    let mut svc = http_proxy_service_with_name(
        &server.configuration,
        gateway.as_ref().clone(),
        "GalaxGatewayProxyService",
    );

    if config.http.enabled {
        let addr = format!("0.0.0.0:{}", config.http.port);
        svc.add_tcp(&addr);
        info!("已启用 HTTP 监听: {}", addr);
    }
    if config.tls.enabled {
        let addr = format!("0.0.0.0:{}", config.tls.port);
        let acceptor = galax_core::GatewayTlsAcceptor {
            state: gateway.state.clone(),
        };
        let callbacks: pingora::listeners::TlsAcceptCallbacks = Box::new(acceptor);
        let mut settings = pingora::listeners::tls::TlsSettings::with_callbacks(callbacks)?;
        if config.tls.enable_h2 {
            settings.enable_h2();
        }
        svc.add_tls_with_settings(&addr, None, settings);
        info!(
            "已启用 HTTPS 监听: {} (以 {} 作为默认 fallback 证书)",
            addr, config.tls.cert
        );
    }

    server.add_service(svc);
    Ok(())
}

/// 构建可观测性服务(health / metrics),仅在 config.observability.enabled 时生效。
fn setup_observability(
    server: &mut Server,
    gateway: &Arc<Gateway>,
    config: &GatewayConfig,
) -> Result<()> {
    if !config.observability.enabled {
        return Ok(());
    }
    let app = HttpServer::new_app(observability::ObservabilityApp::new(
        gateway.clone(),
        &config.observability,
    ));
    let mut svc = Service::new("Observability".to_string(), app);
    let addr = format!("0.0.0.0:{}", config.observability.port);
    svc.add_tcp(&addr);
    server.add_service(svc);
    info!(
        "已启用可观测性管理: {} (/live /ready /health /metrics)",
        addr
    );
    Ok(())
}

/// 构建嵌入式控制台服务,仅在 config.console.enabled 时生效。
fn setup_console(
    server: &mut Server,
    gateway: &Arc<Gateway>,
    config: &GatewayConfig,
    started_at_ms: i64,
    pingora_threads: Option<usize>,
) -> Result<()> {
    if !config.console.enabled {
        return Ok(());
    }
    let system_info = galax_console_server::SystemInfo::from_config(
        config,
        started_at_ms,
        pingora_threads,
        env!("CARGO_PKG_VERSION").to_string(),
        env!("BUILD_PROFILE").to_string(),
    );
    let svc = galax_console_server::ConsoleService::new(
        gateway.clone(),
        system_info,
        config.console.accounts.clone(),
    );
    server.add_service(svc);
    Ok(())
}

fn main() -> Result<()> {
    // 记录进程启动时间(Unix 毫秒),供控制台系统设置页展示运行时长。
    let started_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    // 1. 加载静态启动配置,并据此初始化日志子系统。
    //    日志子系统尚未初始化(其配置正由本步加载),配置加载完成后由下方 info! 补报。
    let opt = Opt::parse_args();
    let config_path = opt
        .conf
        .clone()
        .unwrap_or_else(|| "gateway.yaml".to_string());
    let mut config = GatewayConfig::load_from_opt(&opt)?;
    //    按 config.log 构建 tracing subscriber,经 LogTracer 桥接 `log` facade
    //    (Pingora 与现有代码的 `log::` 宏统一接入,同一套 filter)。全局 subscriber 仅可安装一次。
    logging::init_logger(&config.log)?;

    info!("已加载网关启动配置文件: {}", config_path);
    info!("正在初始化 Galax 网关引擎...");

    // 2. 构建负载均衡器注册表:初始策略为空(discovery_client 由后台服务延迟注入,
    //    策略由 ConfigSourceService 加载初始配置后经 apply_policies 热切换)。
    let lb_registry = Arc::new(LoadBalancerRegistry::new(std::collections::HashMap::new()));

    // 3. 初始化网关引擎:以空配置启动。ConfigSourceService apply 初始配置后开始接受流量。
    //    空窗口期内请求 404(无路由匹配,不碰 lb),链路成立。
    //    全局连接超时来自静态配置 timeout.idle,不支持热更新(路由级 timeout 可覆盖)。
    let global_connect_timeout = config.timeout.connect.map(std::time::Duration::from_secs);
    let global_read_timeout = config.timeout.read.map(std::time::Duration::from_secs);
    let global_write_timeout = config.timeout.write.map(std::time::Duration::from_secs);
    let global_idle_timeout = config.timeout.idle.map(std::time::Duration::from_secs);
    let (global_tcp_keepalive_idle, global_tcp_keepalive_interval, global_tcp_keepalive_count) =
        if let Some(ref tk) = config.timeout.tcp_keepalive {
            (
                tk.idle.map(std::time::Duration::from_secs),
                tk.interval.map(std::time::Duration::from_secs),
                tk.count,
            )
        } else {
            (None, None, None)
        };

    let default_cert_paths = if config.tls.enabled {
        Some((config.tls.cert.clone(), config.tls.key.clone()))
    } else {
        None
    };

    let gateway = Arc::new(Gateway::new(
        lb_registry.clone(),
        DynamicConfig::default(),
        global_connect_timeout,
        global_read_timeout,
        global_write_timeout,
        global_idle_timeout,
        global_tcp_keepalive_idle,
        global_tcp_keepalive_interval,
        global_tcp_keepalive_count,
        default_cert_paths,
    )?);

    // 4. 实例化并启动 Pingora 服务器,透传 pingora 段配置
    // 提前记录 Pingora 线程数:下一行 take().unwrap_or_default 会避免转移 config 整体所有权,
    // 此后可以正常借用 config 供系统信息展示使用。
    let pingora_threads = config.pingora.as_ref().map(|p| p.threads);
    let pingora_conf = config.pingora.take().unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    server.bootstrap();

    setup_gateway_proxy(&mut server, &gateway, &config)?;
    // 5. 注册动态配置源 + 路由自发现 + 健康检查后台服务
    server.add_service(ConfigSourceService::new(
        gateway.clone(),
        config.dynamic_config.clone(),
    ));
    server.add_service(DynamicRouteDiscoveryService::new(
        gateway.clone(),
        lb_registry.clone(),
        config.discovery.clone(),
        config.dynamic_route,
    ));
    server.add_service(health_check::HealthCheckService::new(lb_registry.clone()));

    setup_observability(&mut server, &gateway, &config)?;

    setup_console(
        &mut server,
        &gateway,
        &config,
        started_at_ms,
        pingora_threads,
    )?;

    info!("Galax 网关服务就绪");
    server.run_forever();
}
