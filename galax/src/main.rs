use anyhow::Result;
use log::info;
use std::sync::Arc;
use pingora::proxy::http_proxy_service;
use pingora::server::configuration::Opt;
use pingora::server::Server;

use galax_core::{Gateway, RouteSyncer};
use galax_config::GatewayConfig;
use galax_discovery::LoadBalancerRegistry;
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

    // 创建临时的多线程 Runtime 用来驱动第一步的异步初始化
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // 3. 异步实例化服务发现融合客户端（涉及 Nacos 底层 Tonic 建连，在运行时内部阻塞等待）
    let composite_client = runtime.block_on(config.build_discovery_client())?;

    // 4. 构建初始基础路由注册表（纯同步前缀匹配树操作）
    let route_registry = RouteRegistry::new(config.routes.clone())?;

    info!("静态基础路由表构建完成，已加载静态路由数：{}", route_registry.get_routes().len());

    // 5. 构建负载均衡器注册表（处理懒加载及 SingleFlight）
    let lb_registry = Arc::new(LoadBalancerRegistry::new(composite_client.clone()));

    // 6. 初始化核心引擎网关的组件（带有 ArcSwap 支持运行时热更新）
    let plugin_cache = galax_core::build_plugin_cache(&route_registry, &config.global_plugins);
    let gateway = Gateway::new(route_registry, lb_registry, plugin_cache);

    // 7. 启动动态路由自发现后台同步协程，每 5 秒自动检测服务变更并热更前缀路由匹配树
    let syncer = Arc::new(RouteSyncer::new(
        Arc::new(gateway.clone()),
        composite_client.clone(),
        config.routes,
        config.global_plugins,
    ));

    // 进入刚才创建的 runtime 上下文，以保证后续 syncer.start() 内部的 tokio::spawn 能够正常派发后台任务
    let _guard = runtime.enter();

    // 启动 syncer 后台协程任务（内部依赖刚才 enter 的运行时）
    syncer.start(5);

    // 8. 实例化并启动 Pingora 服务器。
    // 使用 new_with_opt_and_conf，实现配置文件中 pingora 配置字段的直接透传加载
    let pingora_conf = config.pingora.unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    
    server.bootstrap();

    // 构建 Pingora 的 HttpProxyService 并挂载网关引擎
    let mut gateway_service = http_proxy_service(&server.configuration, gateway);
    let listen_addr = format!("0.0.0.0:{}", config.port);
    gateway_service.add_tcp(&listen_addr);
    
    info!("Galax 网关服务就绪，开始在 {} 监听流量", listen_addr);
    
    server.add_service(gateway_service);
    server.run_forever();
}
