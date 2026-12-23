mod node_heartbeat;
mod node_runtime_api;
mod observability;
#[cfg(unix)]
mod proxy_protocol;
mod runtime_view;

use anyhow::{Context, Result};
use log::info;
use pingora::server::configuration::ServerConf;
use std::sync::Arc;

use pingora::proxy::http_proxy_service_with_name;
use pingora::server::Server;
use pingora::server::configuration::Opt;
use pingora::services::listening::Service;

use galax_common::runtime_info::{DynamicConfigInfo, GatewaySystemInfoInput, build_system_info};
use galax_common::{NodeHeartbeat, PortInfo, SystemInfo};
use galax_config::startup::validation::parse_trusted_proxy_list;
use galax_config::{ConfigViewHandle, GatewayConfig};
use galax_core::{
    ControlPlaneConfig, ControlPlaneService, Gateway, L4InboundProxyProtocol, L4ProxyApp,
    ManagedBackgroundTask,
};
use galax_lb::LoadBalancerRegistry;
use galax_model::{RuntimeConfig, SecretString};
use std::collections::HashMap;
use std::time::Duration;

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
        let addr = socket_addr_string(config.http.host, config.http.port);
        svc.add_tcp(&addr);
        info!("已启用 HTTP 监听: {}", addr);
    }
    if config.tls.enabled {
        let addr = socket_addr_string(config.tls.host, config.tls.port);
        let acceptor = gateway.tls_acceptor();
        let callbacks: pingora::listeners::TlsAcceptCallbacks = Box::new(acceptor);
        let mut settings = pingora::listeners::tls::TlsSettings::with_callbacks(callbacks)?;
        if config.tls.enable_h2 {
            settings.enable_h2();
        }
        if let Some(ca_path) = config.tls.client_ca_cert.as_deref() {
            settings
                .set_ca_file(ca_path)
                .with_context(|| format!("加载下游 mTLS 客户端 CA 证书失败: {ca_path}"))?;
            let mode = if config.tls.client_auth_required {
                pingora::tls::ssl::SslVerifyMode::PEER
                    | pingora::tls::ssl::SslVerifyMode::FAIL_IF_NO_PEER_CERT
            } else {
                pingora::tls::ssl::SslVerifyMode::PEER
            };
            settings.set_verify(mode);
            info!(
                "已启用下游 mTLS 双向认证: ca={}, 强制客户端证书={}",
                ca_path, config.tls.client_auth_required
            );
        }
        svc.add_tls_with_settings(&addr, None, settings);
        #[cfg(unix)]
        if config.tls.proxy_protocol {
            let trusted =
                parse_trusted_proxy_list("tls", &config.tls.proxy_protocol_trusted_proxies)?;
            let pre_tls = proxy_protocol::ProxyProtocolPreTls::new(
                trusted,
                Duration::from_millis(config.tls.proxy_protocol_timeout_ms),
                Arc::clone(gateway),
            );
            svc.endpoints().set_pre_tls_callback(Arc::new(pre_tls));
            info!(
                "已为 HTTPS 监听启用入站 PROXY protocol 解析: {}, 可信代理条数={}, 超时={}ms",
                addr,
                config.tls.proxy_protocol_trusted_proxies.len(),
                config.tls.proxy_protocol_timeout_ms
            );
        }
        info!("已启用 HTTPS 监听: {}", addr);
    }

    server.add_service(svc);
    Ok(())
}

/// 将启动配置中声明的所有原生 L4 监听端口合并注册到单一 Pingora `ServerApp` 服务，
/// 避免为每个端口单独拉起一套工作线程池与 Tokio Runtime。
fn setup_l4_proxies(
    server: &mut Server,
    gateway: &Arc<Gateway>,
    config: &GatewayConfig,
) -> Result<()> {
    let mut svc: Option<Service<L4ProxyApp>> = None;
    let mut pp_policies = HashMap::new();
    for listener in &config.l4_listeners {
        if listener.port == 0 || !listener.proxy_protocol {
            continue;
        }
        let scope = format!("l4_listeners[port={}]", listener.port);
        let trusted = parse_trusted_proxy_list(&scope, &listener.trusted_proxies)?;
        pp_policies.insert(
            listener.port,
            L4InboundProxyProtocol {
                trusted_proxies: trusted,
                timeout: Duration::from_millis(listener.proxy_protocol_timeout_ms),
            },
        );
    }
    for listener in &config.l4_listeners {
        if listener.port == 0 {
            continue;
        }
        let target = svc.get_or_insert_with(|| {
            let mut app = gateway.l4_proxy_app();
            if !pp_policies.is_empty() {
                app = app.with_inbound_proxy_protocol(pp_policies.clone());
            }
            Service::new("GalaxL4ProxyService".to_string(), app)
        });
        let addr = socket_addr_string(listener.host, listener.port);
        target.add_tcp(&addr);
        info!(
            "已启用原生 L4 TCP/TLS SNI 透传监听: {} (proxy_protocol={})",
            addr, listener.proxy_protocol
        );
    }
    if let Some(svc) = svc {
        server.add_service(svc);
    }
    Ok(())
}

/// 组装可观测性、控制台等后台服务时共享的运行时上下文。
struct RuntimeServiceContext<'a> {
    server: &'a mut Server,
    gateway: &'a Arc<Gateway>,
    config_view_handle: &'a ConfigViewHandle,
    config: &'a GatewayConfig,
    system_info: &'a SystemInfo,
    node_token: &'a SecretString,
}

/// 构建可观测性服务(health / metrics),仅在 config.observability.enabled 时生效。
fn setup_observability(ctx: RuntimeServiceContext<'_>) -> Result<()> {
    if !ctx.config.observability.enabled {
        return Ok(());
    }
    let app = observability::ObservabilityApp::new(
        ctx.gateway.clone(),
        ctx.config_view_handle.clone(),
        &ctx.config.observability,
        observability::ObservabilityRuntimeInfo {
            system_info: ctx.system_info.clone(),
            node_token: ctx.node_token.clone(),
        },
    );
    let mut svc = Service::new("Observability".to_string(), app);
    // 健康/指标接口低并发,用 background_threads(避免全局 pingora.threads=4 放大)
    svc.threads = Some(ctx.config.background_threads);
    let addr = socket_addr_string(ctx.config.observability.host, ctx.config.observability.port);
    svc.add_tcp(&addr);
    ctx.server.add_service(svc);
    info!(
        "已启用可观测性管理: {} (/live /ready /health /metrics /internal/tap)",
        addr
    );
    Ok(())
}

/// 构建独立控制台模式的节点注册心跳任务，并入 `ControlPlaneService` 统一 `JoinSet`。
fn build_node_heartbeat_task(
    config: &GatewayConfig,
    system_info: &SystemInfo,
    node_token: &SecretString,
) -> Result<Option<ManagedBackgroundTask>> {
    let Some(console_url) = config.console.url.clone() else {
        return Ok(None);
    };
    if node_token.is_empty() {
        anyhow::bail!("配置 console.url 时必须配置 console.token");
    }
    let (_, service_port) = system_info.gateway_listen_info();
    let heartbeat = NodeHeartbeat {
        ip: String::new(),
        service_port,
        observability_port: system_info.observability.port,
        version: system_info.version.clone(),
        started_at: system_info.started_at_ms,
        metadata: String::new(),
    };
    let token = node_token.clone();
    Ok(Some(Box::new(move |shutdown_token| {
        Box::pin(node_heartbeat::run_node_heartbeat_loop(
            heartbeat,
            console_url,
            token,
            shutdown_token,
        ))
    })))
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
    let mut listeners: Vec<(&str, std::net::IpAddr, u16)> = Vec::new();
    if config.http.enabled {
        listeners.push(("HTTP", config.http.host, config.http.port));
    }
    if config.tls.enabled {
        listeners.push(("TLS", config.tls.host, config.tls.port));
    }
    if config.observability.enabled {
        listeners.push((
            "可观测性",
            config.observability.host,
            config.observability.port,
        ));
    }
    for l4 in &config.l4_listeners {
        if l4.port != 0 {
            listeners.push(("L4 透传", l4.host, l4.port));
        }
    }
    for (label, host, port) in listeners {
        let addr = std::net::SocketAddr::new(host, port);
        // bind 成功即 drop:仅作可用性探测,实际监听由 pingora 接管
        std::net::TcpListener::bind(addr).map_err(|e| {
            anyhow::anyhow!("{label} 监听地址 {addr} 绑定失败: {e};请确认端口未被占用后重试")
        })?;
    }
    Ok(())
}

/// 将监听主机与端口格式化为可交给 Pingora 监听的地址串（IPv6 自动带方括号）。
fn socket_addr_string(host: std::net::IpAddr, port: u16) -> String {
    std::net::SocketAddr::new(host, port).to_string()
}

/// 由网关引擎初始化产出、交由统一控制面纳管的后台维护任务集合。
#[derive(Default)]
pub struct InfraBackgroundTasks {
    /// 可选 OTLP 链路追踪批量上报任务。
    pub tracing_export: Option<ManagedBackgroundTask>,
    /// 可选 Redis 分布式后端生命周期与集群拓扑刷新任务。
    pub redis_maintenance: Option<ManagedBackgroundTask>,
}

pub fn assemble_server(
    opt: Opt,
    mut config: GatewayConfig,
    config_path: String,
    gateway: &Arc<Gateway>,
    lb_registry: &Arc<LoadBalancerRegistry>,
    config_view_handle: &ConfigViewHandle,
    infra_tasks: InfraBackgroundTasks,
) -> Result<Server> {
    // 控制台系统信息:须在下方 take 之前调用,以读取 Pingora 工作线程数。
    let (dynamic_config_type, dynamic_config_detail) = config.dynamic_config.display_info();
    let system_info = build_system_info(GatewaySystemInfoInput {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_profile: env!("BUILD_PROFILE").to_string(),
        http: PortInfo {
            enabled: config.http.enabled,
            port: config.http.port,
        },
        tls: PortInfo {
            enabled: config.tls.enabled,
            port: config.tls.port,
        },
        observability: PortInfo {
            enabled: config.observability.enabled,
            port: config.observability.port,
        },
        pingora_threads: config
            .pingora
            .as_ref()
            .and_then(|value| value.get("threads"))
            .and_then(|value| value.as_u64())
            .map(|threads| threads as usize),
        timeout: config.timeout.clone(),
        dynamic_route: config.dynamic_route,
        dynamic_config: DynamicConfigInfo {
            config_type: dynamic_config_type,
            detail: dynamic_config_detail,
        },
        discovery_types: config
            .discovery
            .iter()
            .map(|item| item.type_name().to_string())
            .collect(),
        log: config.log.clone(),
    });
    let node_token = config.console.token.clone();
    // 透传 pingora 段配置;take 仅掏空 pingora 字段,其余字段在下方各 setup 中继续借用。
    let pingora_conf = match config.pingora.take() {
        Some(val) => {
            yaml_serde::from_value::<ServerConf>(val).context("解析 pingora 配置段失败")?
        }
        None => ServerConf::default(),
    };
    let is_upgrade = opt.upgrade;
    let upgrade_sock = pingora_conf.upgrade_sock.clone();
    let mut server = Server::new_with_opt_and_conf(Some(opt), pingora_conf);
    if is_upgrade {
        if upgrade_sock.trim().is_empty() {
            anyhow::bail!(
                "热升级模式 (-u/--upgrade) 必须在 pingora 配置段中设置非空的 upgrade_sock"
            );
        }
        info!(
            "检测到 -u/--upgrade 零停机热升级模式，跳过端口预绑定探测，将通过 upgrade_sock={} 继承旧进程监听套接字",
            upgrade_sock
        );
    } else {
        // 先于 bootstrap 预绑定探测:端口被占用时在此 fail-fast,而非被 pingora 静默吞掉。
        preflight_bind_check(&config)?;
    }
    server.bootstrap();

    setup_gateway_proxy(&mut server, gateway, &config)?;
    setup_l4_proxies(&mut server, gateway, &config)?;
    // 注册统一控制面后台服务（整合动态配置、路由自发现、健康检查、MCP 刷新）
    let node_heartbeat_task = build_node_heartbeat_task(&config, &system_info, &node_token)?;
    server.add_service(ControlPlaneService::new(
        gateway.clone(),
        lb_registry.clone(),
        config_view_handle.clone(),
        ControlPlaneConfig {
            startup_config_path: config_path,
            initial_timeout: config.timeout.clone(),
            initial_log_level: config.log.level.clone(),
            dynamic_config: config.dynamic_config.clone(),
            startup_discovery: config.discovery.clone(),
            dynamic_route: config.dynamic_route,
            dynamic_route_poll_interval: std::time::Duration::from_secs(
                config.dynamic_route_poll_interval_secs,
            ),
            background_threads: config.background_threads,
            update_log_level: std::sync::Arc::new(galax_common::logging::update_log_level),
            node_heartbeat_task,
            tracing_export_task: infra_tasks.tracing_export,
            redis_maintenance_task: infra_tasks.redis_maintenance,
            redis_fail_fast: config.redis.enabled && config.redis.pool.fail_fast,
        },
    ));

    setup_observability(RuntimeServiceContext {
        server: &mut server,
        gateway,
        config_view_handle,
        config: &config,
        system_info: &system_info,
        node_token: &node_token,
    })?;
    Ok(server)
}

/// 解析命令行参数并启动网关。
///
/// # Errors
/// 启动配置加载、日志初始化、网关构建或 Pingora 服务组装失败时返回错误。
pub fn run() -> Result<()> {
    run_with_opt(Opt::parse_args())
}

/// 使用指定 Pingora 命令行参数启动网关，供集成测试和嵌入场景复用。
///
/// # Errors
/// 启动配置加载、日志初始化、网关构建或 Pingora 服务组装失败时返回错误。
pub fn run_with_opt(opt: Opt) -> Result<()> {
    // 1. 加载静态启动配置,并据此初始化日志子系统。
    //    日志子系统尚未初始化(其配置正由本步加载),配置加载完成后由下方 info! 补报。
    // 默认配置路径策略：相对进程当前工作目录解析，仓库根目录下默认指向 configs/gateway.yaml；
    // 生产部署建议显式传入 -c 指定配置路径。
    let config_path = opt
        .conf
        .clone()
        .unwrap_or_else(|| "configs/gateway.yaml".to_string());
    let config = GatewayConfig::load_from_path(&config_path)?;
    //    按 config.log 构建 tracing subscriber,经 LogTracer 桥接 `log` facade
    //    (Pingora 与现有代码的 `log::` 宏统一接入,同一套 filter)。全局 subscriber 仅可安装一次。
    galax_common::logging::init_logger(&config.log)?;

    info!("已加载启动配置文件: {}", config_path);
    info!("正在初始化 Galax 网关引擎...");

    // 2. 配置只读视图句柄；负载均衡注册表由 Gateway 独占创建并注入 Composite 发现客户端，
    //    控制面配置监听循环加载初始配置后经 apply_policies 热切换策略。
    let config_view_handle = ConfigViewHandle::default();

    // 3. 初始化网关引擎:以空配置启动。控制面配置监听循环应用初始配置后开始接受流量。
    let default_cert_paths = if config.tls.enabled {
        Some((config.tls.cert.clone(), config.tls.key.clone()))
    } else {
        None
    };

    let (gateway, tracing_export_task, redis_maintenance_task) = Gateway::new_with_infra(
        RuntimeConfig::default(),
        config.timeout.clone(),
        default_cert_paths,
        &config.tracing,
        &config.redis,
    )?;
    let gateway = Arc::new(gateway);
    let lb_registry = gateway.lb_registry();

    // 4. 组装 Pingora 服务器:移交 config 所有权,内部完成系统信息构造、pingora 段消费
    //    与全部服务挂载;时序约束收敛于 assemble_server 内。
    let server = assemble_server(
        opt,
        config,
        config_path,
        &gateway,
        &lb_registry,
        &config_view_handle,
        InfraBackgroundTasks {
            tracing_export: tracing_export_task,
            redis_maintenance: redis_maintenance_task,
        },
    )?;

    info!("Galax 网关服务就绪");
    server.run_forever();
}
