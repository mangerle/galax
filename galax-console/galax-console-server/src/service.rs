use axum::{
    Router,
    middleware::from_fn_with_state,
    routing::{delete, get, post, put},
};
use galax_config::{ConfigStore, ConsoleAccount};
use galax_core::Gateway;
use galax_lb::LoadBalancerRegistry;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;

use crate::handlers::*;
use crate::static_files::setup_frontend_routing;

/// 单个监听端口的启用状态与端口号,用于系统信息只读展示。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub enabled: bool,
    pub port: u16,
}

/// 网关运行时系统信息快照。
///
/// 由 `galax` 入口在启动期一次性构造(版本号、启动时间、静态配置关键字段),
/// 经 [`ConsoleService`] 注入 [`AppState`],供系统设置页面只读展示。
/// 全部字段均为静态快照,运行期不变;运行时长由前端基于 `started_at_ms` 自行计算刷新。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// 网关版本号,取自 `galax` crate 的 `CARGO_PKG_VERSION`
    pub version: String,
    /// 编译模式, "debug" 或 "release"
    pub build_profile: String,
    /// 进程启动时间(Unix 毫秒时间戳)
    pub started_at_ms: i64,
    /// 明文 HTTP 监听
    pub http: PortInfo,
    /// 下游 TLS(HTTPS) 监听
    pub tls: PortInfo,
    /// 可观测性管理端口
    pub observability: PortInfo,
    /// 控制台监听端口
    pub console_port: u16,
    /// Pingora 工作线程数
    pub pingora_threads: Option<usize>,
    /// 全局建连超时(秒)
    pub connect_timeout_secs: Option<u64>,
    /// 全局读超时(秒)
    pub read_timeout_secs: Option<u64>,
    /// 全局写超时(秒)
    pub write_timeout_secs: Option<u64>,
    /// 全局空闲超时(秒)
    pub idle_timeout_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 空闲探测时间(秒)
    pub tcp_keepalive_idle_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 探测间隔(秒)
    pub tcp_keepalive_interval_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 最大失败次数
    pub tcp_keepalive_count: Option<u64>,
    /// 是否启用服务发现兜底路由自动同步
    pub dynamic_route: bool,
    /// 动态配置源类型:"File" 或 "Nacos"
    pub dynamic_config_type: String,
    /// 动态配置源详情:File 为文件路径,Nacos 为 server_addr + data_id
    pub dynamic_config_detail: String,
    /// 已配置的服务发现源类型列表
    pub discovery_types: Vec<String>,
    /// 日志级别过滤器(配置值,未配置时显示默认 info)
    pub log_level: String,
    /// 日志输出格式
    pub log_format: String,
}

impl SystemInfo {
    /// 从网关静态配置中提取快照并映射构建为系统信息。
    pub fn from_config(
        config: &galax_config::GatewayConfig,
        started_at_ms: i64,
        pingora_threads: Option<usize>,
        version: String,
        build_profile: String,
    ) -> Self {
        let (dynamic_config_type, dynamic_config_detail) = match &config.dynamic_config {
            galax_config::DynamicConfigSpec::File { path } => ("File".to_string(), path.clone()),
            galax_config::DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => (
                "Nacos".to_string(),
                format!("{} (data_id={})", server_addr, data_id),
            ),
            galax_config::DynamicConfigSpec::Mysql { url } => (
                "Mysql".to_string(),
                // 脱敏连接串中的用户名:密码段,避免凭证明文出现在系统信息页
                galax_config::store::mysql::mask_mysql_url(url),
            ),
        };
        let discovery_types = config
            .discovery
            .iter()
            .map(|d| match d {
                galax_config::DiscoveryConfig::Static { .. } => "Static".to_string(),
                galax_config::DiscoveryConfig::Nacos { .. } => "Nacos".to_string(),
            })
            .collect::<Vec<_>>();
        let log_format = match config.log.format {
            galax_config::LogFormat::Full => "full",
            galax_config::LogFormat::Compact => "compact",
            galax_config::LogFormat::Pretty => "pretty",
            galax_config::LogFormat::Json => "json",
        };

        let tcp_keepalive = config.timeout.tcp_keepalive.as_ref();

        Self {
            version,
            build_profile,
            started_at_ms,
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
            console_port: config.console.port,
            pingora_threads,
            connect_timeout_secs: config.timeout.connect,
            read_timeout_secs: config.timeout.read,
            write_timeout_secs: config.timeout.write,
            idle_timeout_secs: config.timeout.idle,
            tcp_keepalive_idle_secs: tcp_keepalive.and_then(|tk| tk.idle),
            tcp_keepalive_interval_secs: tcp_keepalive.and_then(|tk| tk.interval),
            tcp_keepalive_count: tcp_keepalive.and_then(|tk| tk.count),
            dynamic_route: config.dynamic_route,
            dynamic_config_type,
            dynamic_config_detail,
            discovery_types,
            log_level: config
                .log
                .level
                .clone()
                .unwrap_or_else(|| "info".to_string()),
            log_format: log_format.to_string(),
        }
    }
}

/// 登录会话,记录用户名与过期时间。
#[derive(Debug, Clone)]
pub struct Session {
    /// 登录用户名。
    pub username: String,
    /// 会话过期时间。
    pub expires_at: SystemTime,
}

impl Session {
    /// 是否已过期。
    pub fn is_expired(&self) -> bool {
        SystemTime::now() >= self.expires_at
    }
}

// 系统共享状态，保护配置读写并指向统一的配置仓库
pub struct AppState {
    pub config_store: Arc<dyn ConfigStore>,
    pub system_info: Arc<SystemInfo>,
    /// 网关核心引擎
    pub gateway: Arc<Gateway>,
    /// 负载均衡器注册表,供控制台查询运行时实时服务实例。
    pub lb_registry: Arc<LoadBalancerRegistry>,
    /// 控制台登录账户列表(已应用默认账户回落)。
    pub accounts: Vec<ConsoleAccount>,
    /// 登录会话表:token -> 会话。
    pub sessions: Arc<RwLock<HashMap<String, Session>>>,
}

// 统一 API 响应包装
#[derive(serde::Serialize)]
pub struct ApiResponse<T> {
    pub code: u16,
    pub data: T,
    pub message: String,
}

impl<T> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            code: 200,
            data,
            message: "success".to_string(),
        }
    }
}

// ==================== 5. 内部静态 Axum 启动函数 ====================

async fn start_console_server(
    config_store: Arc<dyn ConfigStore>,
    system_info: SystemInfo,
    accounts: Vec<ConsoleAccount>,
    gateway: Arc<Gateway>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let lb_registry = gateway.lb_registry.clone();
    // 监听端口取自 system_info.console_port,避免与 SystemInfo 字段冗余。
    let port = system_info.console_port;
    log::info!("正在初始化控制台后台 API 并读取配置源...");

    // 未配置账户时回落到内置默认账户,保证开箱即用体验。
    let accounts = if accounts.is_empty() {
        log::warn!(
            "控制台未配置账户,使用内置默认账户 admin/admin123,请尽快在配置文件中设置自定义账户"
        );
        vec![ConsoleAccount {
            username: "admin".to_string(),
            password: "admin123".to_string(),
        }]
    } else {
        accounts
    };

    let state = Arc::new(AppState {
        config_store,
        system_info: Arc::new(system_info),
        gateway,
        lb_registry,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        accounts,
    });

    // 启动后台定时任务，每小时自动清理 sessions 中的过期会话，规避内存泄露风险
    let sessions_cleaner = state.sessions.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            let mut guard = sessions_cleaner.write().await;
            let before_count = guard.len();
            guard.retain(|_, session| !session.is_expired());
            let after_count = guard.len();
            if before_count > after_count {
                log::info!(
                    "控制台会话清理器：已成功剔除 {} 个过期的会话，当前活跃会话数：{}",
                    before_count - after_count,
                    after_count
                );
            }
        }
    });

    // 登录接口为公开路由,不经过认证中间件;其余 API 均需携带有效会话 token。

    let public_router = Router::new().route("/session/login", post(login_handler));

    let protected_router = Router::new()
        .route("/session/logout", post(logout_handler))
        .route("/user/info", get(user_info_handler))
        .route("/system/info", get(system_info_handler))
        .route("/system/metrics", get(metrics_handler))
        .route("/routes", get(get_routes).post(create_route))
        .route("/routes/:id", put(update_route).delete(delete_route))
        .route("/routes/:id/plugins", get(get_route_plugins))
        .route("/routes/:id/plugins/:name", put(update_route_plugin))
        .route("/services", get(get_services))
        .route("/services/:name", put(update_service_config))
        .route(
            "/discovery-sources",
            get(list_discovery_sources).post(create_discovery_source),
        )
        .route(
            "/discovery-sources/:id",
            put(update_discovery_source).delete(delete_discovery_source),
        )
        .route("/global-plugins", get(get_global_plugins))
        .route("/global-plugins/:name", put(update_global_plugin))
        .route("/domains", get(get_domains).post(create_domain))
        .route("/domains/:name", delete(delete_domain))
        .route(
            "/tls-certificates",
            get(get_tls_certificates).post(create_tls_certificate),
        )
        .route("/tls-certificates/:id", delete(delete_tls_certificate))
        .route(
            "/mcp/services",
            get(get_mcp_services).post(create_mcp_service),
        )
        .route(
            "/mcp/services/:id",
            put(update_mcp_service).delete(delete_mcp_service),
        )
        .route("/mcp/services/:id/tools", get(get_mcp_service_tools))
        .layer(from_fn_with_state(state.clone(), auth_middleware));

    let api_router = Router::new()
        .merge(public_router)
        .merge(protected_router)
        .with_state(state);

    let cors = CorsLayer::permissive();
    let app = Router::new().nest("/api", api_router).layer(cors);

    let app = setup_frontend_routing(app);

    let addr = format!("0.0.0.0:{}", port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    log::info!("控制台服务已成功启动，正在监听地址: http://{}", addr);

    axum::serve(listener, app).await?;
    Ok(())
}

// ==================== 6. 实现 Pingora 的 Service 生命周期接口 ====================

pub struct ConsoleService {
    gateway: Arc<Gateway>,
    system_info: SystemInfo,
    accounts: Vec<ConsoleAccount>,
}

impl ConsoleService {
    pub fn new(
        gateway: Arc<Gateway>,
        system_info: SystemInfo,
        accounts: Vec<ConsoleAccount>,
    ) -> Self {
        Self {
            gateway,
            system_info,
            accounts,
        }
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for ConsoleService {
    async fn start_service(
        &mut self,
        _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("控制台集成服务已启动，等待网关动态配置仓库就绪...");
        let store = loop {
            if let Some(s) = self.gateway.get_config_store() {
                break s;
            }
            self.gateway.config_store_notify.notified().await;
        };

        log::info!(
            "网关动态配置仓库已就绪，正在拉起嵌入式控制台网页与API服务 (端口: {})...",
            self.system_info.console_port
        );

        tokio::select! {
            res = start_console_server(
                store,
                self.system_info.clone(),
                self.accounts.clone(),
                self.gateway.clone(),
            ) => {
                if let Err(e) = res {
                    log::error!("控制台后台服务异常退出: {:?}", e);
                }
            }
            _ = shutdown.changed() => {
                log::info!("控制台服务收到优雅停机信号，正在退出");
            }
        }
    }

    fn name(&self) -> &str {
        "ConsoleService"
    }
}
