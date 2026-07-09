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
        default_cert_paths,
    )?);

    // 4. 实例化并启动 Pingora 服务器,透传 pingora 段配置
    // 提前记录 Pingora 线程数:下一行 take().unwrap_or_default 会避免转移 config 整体所有权,
    // 此后可以正常借用 config 供系统信息展示使用。
    let pingora_threads = config.pingora.as_ref().map(|p| p.threads);
    let pingora_conf = config.pingora.take().unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    server.bootstrap();

    // 构建 Pingora 的 HttpProxyService 并挂载网关引擎。
    // 这里 clone 的上 `Gateway`(不是 Arc<Gateway>),满足 Pingora 内部对值类型的要求。
    // 浅克隆语义详见 engine.rs 的 `impl Clone for Gateway`:
    // 所有 ArcSwap 容器共享,因此 Pingora 内的副本能即时看到后台服务对 state 的更新。
    let mut gateway_service = http_proxy_service_with_name(
        &server.configuration,
        gateway.as_ref().clone(),
        "GalaxGatewayProxyService",
    );

    // 业务监听端口:明文 HTTP 与下游 TLS 终止(HTTPS)相互独立,至少启用其一(已由
    // validate 校验)。二者挂载到同一个 HttpProxyService 上,共享路由树与插件链——
    // 这是 Pingora Listeners 原生支持的多端点能力,无需额外接线。
    if config.http.enabled {
        let http_addr = format!("0.0.0.0:{}", config.http.port);
        gateway_service.add_tcp(&http_addr);
        info!("已启用 HTTP 监听: {}", http_addr);
    }
    if config.tls.enabled {
        let tls_addr = format!("0.0.0.0:{}", config.tls.port);

        // 动态匹配 SNI 的握手回调
        let tls_acceptor = galax_core::GatewayTlsAcceptor {
            state: gateway.state.clone(),
        };
        let my_callbacks: pingora::listeners::TlsAcceptCallbacks = Box::new(tls_acceptor);
        let mut tls_settings = pingora::listeners::tls::TlsSettings::with_callbacks(my_callbacks)?;
        tls_settings.enable_h2();

        // 注册到网关 TLS 端口监听中，以提供多证书动态 SNI 握手支持
        gateway_service.add_tls_with_settings(&tls_addr, None, tls_settings);
        info!(
            "已启用 HTTPS 监听: {} (以 {} 作为默认 fallback 证书)",
            tls_addr, config.tls.cert
        );
    }

    // 5. 注册动态配置源服务:在 Pingora Runtime 内构造 ConfigSource + 初始加载 + 监听消费。
    //    Nacos 等客户端的长连接由 Pingora Runtime 持续驱动,避免临时 Runtime 销毁后断连。
    let config_source_service =
        ConfigSourceService::new(gateway.clone(), config.dynamic_config.clone());
    server.add_service(config_source_service);

    // 6. 注册服务发现客户端注入 + 路由自发现服务(总是注册以注入 discovery_client;
    //    是否衍生兜底路由由 dynamic_route 开关控制)。
    let route_discovery_service = DynamicRouteDiscoveryService::new(
        gateway.clone(),
        lb_registry.clone(),
        config.discovery.clone(),
        config.dynamic_route,
    );
    server.add_service(route_discovery_service);

    // 7. 注册健康检查后台服务: 定期对所有已懒加载的服务执行健康探测。
    //    只有配置了 health_check 的服务才会被检查。
    let health_check_service = health_check::HealthCheckService::new(lb_registry.clone());
    server.add_service(health_check_service);

    server.add_service(gateway_service);

    // 8. 可观测性管理端口(健康检查 + Prometheus 指标),独立于业务端口。
    //    仅在 observability.enabled 时启动;复用 prometheus 全局 registry,
    //    /metrics 与 Pingora 自身指标统一暴露。
    if config.observability.enabled {
        let observability_app = HttpServer::new_app(observability::ObservabilityApp::new(
            gateway.clone(),
            &config.observability,
        ));
        let mut observability_service =
            Service::new("Observability".to_string(), observability_app);
        let observability_addr = format!("0.0.0.0:{}", config.observability.port);
        observability_service.add_tcp(&observability_addr);
        server.add_service(observability_service);
        info!(
            "已启用可观测性管理: {} (/live /ready /health /metrics)",
            observability_addr
        );
    }

    // 9. 嵌入式控制台管理服务(可视化页面与 API 服务)。
    //    在 `console.enabled` 时拉起；由 `galax-console` 内部高内聚处理服务拉起与等待逻辑。
    if config.console.enabled {
        let system_info = galax_console_server::SystemInfo::from_config(
            &config,
            started_at_ms,
            pingora_threads,
            env!("CARGO_PKG_VERSION").to_string(),
            env!("BUILD_PROFILE").to_string(),
        );
        let console_service = galax_console_server::ConsoleService::new(
            gateway.clone(),
            std::path::PathBuf::from(config_path),
            config.console.port,
            system_info,
            config.console.accounts.clone(),
        );
        server.add_service(console_service);
    }

    info!("Galax 网关服务就绪");
    server.run_forever();
}
