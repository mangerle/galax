mod config_store;
mod dynamic_route;
mod health_check;
mod logging;
mod observability;

use anyhow::Result;
use log::info;
use std::collections::HashMap;
use std::sync::Arc;

use pingora::apps::http_app::HttpServer;
use pingora::proxy::http_proxy_service_with_name;
use pingora::server::Server;
use pingora::server::configuration::Opt;
use pingora::services::listening::Service;

use config_store::ConfigStoreService;
use dynamic_route::DynamicRouteDiscoveryService;
use galax_config::{DynamicConfig, GatewayConfig};
use galax_core::{Gateway, McpRefreshService};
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
        info!("已启用 HTTPS 监听: {}", addr);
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
    system_info: galax_console_server::SystemInfo,
) -> Result<()> {
    if !config.console.enabled {
        return Ok(());
    }
    let svc = galax_console_server::ConsoleService::new(
        gateway.clone(),
        system_info,
        config.console.accounts.clone(),
        config.console.effective_jwt_secret(),
    );
    server.add_service(svc);
    Ok(())
}

/// 组装 Pingora 服务器:消费 `pingora` 段配置创建并 bootstrap 服务器,随后挂载代理、
/// 后台、可观测性与控制台四类服务。
///
/// 将 `config.pingora.take()` 与所有依赖被 take 削弱的 config 的 setup 收敛于此,
/// 使 `main` 主体不接触半残的 config--读代码时无需推理"take 之后哪些字段仍可用"。
fn assemble_server(
    opt: Opt,
    config: &mut GatewayConfig,
    gateway: &Arc<Gateway>,
    lb_registry: &Arc<LoadBalancerRegistry>,
    system_info: galax_console_server::SystemInfo,
) -> Result<Server> {
    // 透传 pingora 段配置;take 仅掏空 pingora 字段,其余字段在下方各 setup 中继续借用。
    let pingora_conf = config.pingora.take().unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    server.bootstrap();

    setup_gateway_proxy(&mut server, gateway, config)?;
    // 注册动态配置 + 路由自发现 + 健康检查后台服务
    server.add_service(ConfigStoreService::new(
        gateway.clone(),
        config.dynamic_config.clone(),
        config.discovery.clone(),
    ));
    server.add_service(DynamicRouteDiscoveryService::new(
        gateway.clone(),
        lb_registry.clone(),
        config.dynamic_route,
    ));
    server.add_service(health_check::HealthCheckService::new(lb_registry.clone()));
    server.add_service(McpRefreshService::new(gateway.clone()));

    setup_observability(&mut server, gateway, config)?;
    setup_console(&mut server, gateway, config, system_info)?;
    Ok(server)
}

fn main() -> Result<()> {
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

    info!("已加载启动配置文件: {}", config_path);
    info!("正在初始化 Galax 网关引擎...");

    // 2. 构建负载均衡器注册表:初始策略为空(discovery_client 由后台服务延迟注入,
    //    策略由 ConfigStoreService 加载初始配置后经 apply_policies 热切换)。
    let lb_registry = Arc::new(LoadBalancerRegistry::new(HashMap::new()));

    // 3. 初始化网关引擎:以空配置启动。ConfigStoreService apply 初始配置后开始接受流量。
    let default_cert_paths = if config.tls.enabled {
        Some((config.tls.cert.clone(), config.tls.key.clone()))
    } else {
        None
    };

    let gateway = Arc::new(Gateway::new(
        lb_registry.clone(),
        DynamicConfig::default(),
        config.timeout.clone(),
        default_cert_paths,
    )?);

    // 构造控制台系统信息快照:须在下方 `config.pingora.take()` 之前调用,以读取 Pingora
    // 工作线程数。启动时间与线程数均由 from_config 内部获取,不再向 main 泄漏收集职责。
    let system_info = galax_console_server::SystemInfo::from_config(
        &config,
        env!("CARGO_PKG_VERSION").to_string(),
        env!("BUILD_PROFILE").to_string(),
    );

    // 4. 组装 Pingora 服务器:内部消费 pingora 段配置并挂载全部服务,
    //    config 经 take 削弱的范围收敛于 assemble_server 内,不外泄至 main。
    let server = assemble_server(opt, &mut config, &gateway, &lb_registry, system_info)?;

    info!("Galax 网关服务就绪");
    server.run_forever();
}
