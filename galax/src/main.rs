use anyhow::Result;
use log::info;
use std::sync::Arc;

use pingora::proxy::http_proxy_service;
use pingora::server::configuration::Opt;
use pingora::server::Server;

use galax_config::GatewayConfig;
use galax_core::{ConfigWatchService, DynamicRouteDiscoveryService, Gateway};
use galax_lb::LoadBalancerRegistry;

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,nacos_sdk=error,tracing=warn"))
        .target(env_logger::Target::Stdout)
        .format_timestamp_millis()
        .init();

    info!("正在初始化 Galax 网关引擎...");

    // 2. 初始化命令行参数解析并加载「静态启动配置」(port / discovery / dynamic_config / pingora ...)
    let opt = Opt::parse_args();
    let config = GatewayConfig::load_from_opt(&opt)?;

    // 3. 使用一次性局部单线程 Runtime 完成所有异步初始化(服务发现 + 动态配置初始加载 + 监听器注册)。
    //    结束后 Runtime 即刻销毁,后续由 Pingora 引擎自身的多线程运行时接管。
    let (composite_client, initial_config, config_rx) = {
        let temp_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        temp_rt.block_on(async {
            // 3.1 构建服务发现融合客户端
            let composite_client = config.build_discovery_client().await?;

            // 3.2 根据 dynamic_config 规格构造 ConfigSource,并拉取初始动态配置
            //     watch() 内部自建通道、启动后台线程,直接返回 Receiver,
            //     任何"路径不可达"类错误都会显式失败,不会出现静默未监听状态
            let config_source = config.dynamic_config.build().await?;
            let initial_config = config_source.load_config().await?;
            let config_rx = config_source.watch().await?;

            Ok::<_, anyhow::Error>((composite_client, initial_config, config_rx))
        })?
    };

    info!(
        "初始动态配置已就绪:routes={}, global_plugins={}, services={}",
        initial_config.routes.len(),
        initial_config.global_plugins.len(),
        initial_config.services.len(),
    );

    // 4. 构建负载均衡器注册表:初始策略来自动态配置,后续经由 apply_policies 热切换
    let initial_policies: std::collections::HashMap<String, String> = initial_config
        .services
        .iter()
        .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
        .collect();
    let lb_registry = Arc::new(LoadBalancerRegistry::new(
        composite_client.clone(),
        initial_policies,
    ));

    // 5. 初始化核心网关引擎(内部完成初始 GatewayState 构建 + ArcSwap 挂载)
    let gateway = Arc::new(Gateway::new(lb_registry, initial_config)?);

    // 6. 实例化并启动 Pingora 服务器,透传 pingora 段配置
    let pingora_conf = config.pingora.unwrap_or_default();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    server.bootstrap();

    // 构建 Pingora 的 HttpProxyService 并挂载网关引擎。
    // 这里 clone 的是 `Gateway`(不是 Arc<Gateway>),目的是满足 Pingora
    // 内部对值类型的要求(ProxyHttp trait 对象是 'static 持有)。
    // 浅克隆语义详见 engine.rs 的 `impl Clone for Gateway`:
    // 所有 ArcSwap 容器共享,因此 Pingora 内的副本能即时看到后台服务对 state 的更新。
    let mut gateway_service = http_proxy_service(&server.configuration, gateway.as_ref().clone());
    let listen_addr = format!("0.0.0.0:{}", config.port);
    gateway_service.add_tcp(&listen_addr);

    // 7. 注册动态配置监听后台服务,接管 ConfigSource 推送到 Gateway::apply_dynamic 的桥接
    let config_watch_service = ConfigWatchService::new(gateway.clone(), config_rx);
    server.add_service(config_watch_service);

    // 8. 根据配置决定是否注册「服务发现衍生兜底路由」的动态自发现后台同步服务
    if config.dynamic_route {
        let route_discovery_service = DynamicRouteDiscoveryService::new(
            gateway.clone(),
            composite_client.clone(),
        );
        server.add_service(route_discovery_service);
    }

    server.add_service(gateway_service);

    info!("Galax 网关服务就绪,开始在 {} 监听流量", listen_addr);
    server.run_forever();
}
