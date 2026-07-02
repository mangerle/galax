use anyhow::Result;
use log::info;
use std::sync::Arc;
use pingora::proxy::http_proxy_service;
use pingora::server::configuration::Opt;
use pingora::server::Server;

use galax_core::{DynamicRouteDiscoveryService, Gateway};
use galax_config::GatewayConfig;

use galax_lb::LoadBalancerRegistry;
use galax_router::RouteRegistry;

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,nacos_sdk=error,tracing=warn"))
        .target(env_logger::Target::Stdout)
        .format_timestamp_millis()
        .init();

    info!("正在初始化 Galax 网关引擎...");

    // 2. 初始化命令行参数解析并加载配置文件（支持自定义路径与默认 gateway.yaml 兜底）
    let opt = Opt::parse_args();
    let config = GatewayConfig::load_from_opt(&opt)?;

    // 3. 异步实例化服务发现融合客户端（利用一次性局部的单线程 Runtime 进行初始化，初始化完成后即刻销毁释放）
    let composite_client = {
        let temp_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        temp_rt.block_on(config.build_discovery_client())?
    };

    // 4. 构建初始基础路由注册表（纯同步前缀匹配树操作）
    let route_registry = RouteRegistry::new(config.routes.clone())?;

    info!("静态基础路由表构建完成，已加载静态路由数：{}", route_registry.get_routes().len());

    // 5. 构建负载均衡器注册表（处理懒加载及 SingleFlight）
    let service_policies: std::collections::HashMap<String, String> = config
        .services
        .iter()
        .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
        .collect();
    let lb_registry = Arc::new(LoadBalancerRegistry::new(composite_client.clone(), service_policies));

    // 6. 初始化核心引擎网关的组件（带有 ArcSwap 支持运行时热更新）
    let plugin_cache = galax_core::build_plugin_cache(&route_registry, &config.global_plugins);
    let gateway = Gateway::new(route_registry, lb_registry, plugin_cache);

    // 7. 实例化并启动 Pingora 服务器。
    // 使用 new_with_opt_and_conf，实现配置文件中 pingora 配置字段的直接透传加载
    let pingora_conf = config.pingora.unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    
    server.bootstrap();


    // 构建 Pingora 的 HttpProxyService 并挂载网关引擎
    let mut gateway_service = http_proxy_service(&server.configuration, gateway.clone());
    let listen_addr = format!("0.0.0.0:{}", config.port);
    gateway_service.add_tcp(&listen_addr);

    // 7. 根据配置决定是否注册动态路由自发现后台同步服务（实现了 pingora::services::Service）
    if config.dynamic_route {
        // 注册为后台服务，由 Pingora 引擎自身的多线程运行时统一托管和运行，提供优雅停机保障
        let route_discovery_service = DynamicRouteDiscoveryService::new(
            Arc::new(gateway.clone()),
            composite_client.clone(),
            config.routes.clone(),
            config.global_plugins.clone(),
        );
        server.add_service(route_discovery_service);
    }

    server.add_service(gateway_service);

    info!("Galax 网关服务就绪，开始在 {} 监听流量", listen_addr);
    server.run_forever();
}
