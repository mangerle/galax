use std::sync::Arc;
use std::time::Instant;

use crate::admin::{AdminStore, MysqlAdminStore, NodeRegistration};
use crate::application::{
    CertificateApplication, DiscoveryApplication, DomainApplication, McpApplication,
    PluginApplication, RouteApplication, ServiceApplication, UserApplication,
};
use crate::models::SystemMetrics;
use crate::runtime::{LocalRuntimeView, RuntimeView};
use galax_config::{AdminDatabaseConfig, ConfigStore, ConfigStoreHandle};
use galax_core::Gateway;
use jsonwebtoken::{DecodingKey, EncodingKey, Validation};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

mod metrics;
mod process_metrics;
mod server;
mod system_info;

pub(crate) use metrics::ConsoleMetrics;
pub(crate) use process_metrics::register_process_collector;
pub use server::{StandaloneConsoleConfig, run_standalone_console};
pub use system_info::{PortInfo, SystemInfo};

/// 控制台运行模式（用于前端判断是否展示跨节点选择器）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConsoleMode {
    /// 嵌入网关进程内，仅能查询本节点运行态
    Embedded,
    /// 独立控制台进程，可查询节点注册表中的多个节点并聚合
    Standalone,
}

/// 控制台全局状态
pub struct AppState {
    pub config_store: Arc<dyn ConfigStore>,
    pub(crate) admin_store: Arc<dyn AdminStore>,
    pub(crate) runtime_view: Arc<dyn RuntimeView>,
    /// 控制台本地静态配置快照（用于节点系统信息不可用时的兜底展示）
    pub system_info: Arc<SystemInfo>,
    /// 控制台实例级指标集合
    pub(crate) metrics: Arc<ConsoleMetrics>,
    /// 预构建的 JWT 签名密钥（启动期初始化校验，避免请求热路径重复构建）
    pub(crate) jwt_encoding_key: EncodingKey,
    /// 预构建的 JWT 验签密钥
    pub(crate) jwt_decoding_key: DecodingKey,
    /// 预构建的 JWT 校验规则（锁定 HS256、强制 nbf 与 exp/sub，避免每次请求重复堆分配）
    pub(crate) jwt_validation: Validation,
    /// 首次初始化并发闸(限制 setup/init 并发,缓解 argon2 哈希 DoS)
    pub(crate) setup_semaphore: Arc<Semaphore>,
    /// 监控指标短时快照缓存(1 秒级 TTL，避免多客户端高频轮询放大重复采集开销)
    pub(crate) metrics_cache: Mutex<Option<(Instant, Arc<SystemMetrics>)>>,
    /// 节点内部接口与心跳共享令牌
    pub(crate) node_token: String,
    /// 控制台运行模式
    pub(crate) console_mode: ConsoleMode,
    service_app: ServiceApplication,
    discovery_app: DiscoveryApplication,
    mcp_app: McpApplication,
    certificate_app: CertificateApplication,
    route_app: RouteApplication,
    domain_app: DomainApplication,
    plugin_app: PluginApplication,
    user_app: UserApplication,
}

/// 构造 [`AppState`] 所需参数集合。
pub(crate) struct AppStateInit {
    pub(crate) config_store: Arc<dyn ConfigStore>,
    pub(crate) admin_store: Arc<dyn AdminStore>,
    pub(crate) runtime_view: Arc<dyn RuntimeView>,
    pub(crate) system_info: Arc<SystemInfo>,
    pub(crate) metrics: Arc<ConsoleMetrics>,
    pub(crate) jwt_encoding_key: EncodingKey,
    pub(crate) jwt_decoding_key: DecodingKey,
    pub(crate) jwt_validation: Validation,
    pub(crate) node_token: String,
    pub(crate) console_mode: ConsoleMode,
}

impl AppState {
    /// 启动期一次性初始化全局状态与全部应用服务实例，避免每个 HTTP 请求重复 clone Arc 构造句柄。
    pub(crate) fn new(init: AppStateInit) -> Self {
        let service_app =
            ServiceApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let discovery_app =
            DiscoveryApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let mcp_app = McpApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let certificate_app = CertificateApplication::new(init.config_store.clone());
        let route_app = RouteApplication::new(init.config_store.clone());
        let domain_app = DomainApplication::new(init.config_store.clone());
        let plugin_app = PluginApplication::new(init.config_store.clone());
        let user_app = UserApplication::new(init.admin_store.clone());
        Self {
            config_store: init.config_store,
            admin_store: init.admin_store,
            runtime_view: init.runtime_view,
            system_info: init.system_info,
            metrics: init.metrics,
            jwt_encoding_key: init.jwt_encoding_key,
            jwt_decoding_key: init.jwt_decoding_key,
            jwt_validation: init.jwt_validation,
            setup_semaphore: Arc::new(Semaphore::new(1)),
            metrics_cache: Mutex::new(None),
            node_token: init.node_token,
            console_mode: init.console_mode,
            service_app,
            discovery_app,
            mcp_app,
            certificate_app,
            route_app,
            domain_app,
            plugin_app,
            user_app,
        }
    }

    /// 读取配置仓库装饰器维护的权威共享快照。
    ///
    /// 自定义测试仓库未提供快照能力时才退化为一次后端加载。
    pub(crate) async fn load_config_cached(
        &self,
    ) -> anyhow::Result<Arc<galax_model::DynamicConfig>> {
        crate::application::load_config_snapshot(&self.config_store).await
    }

    pub(crate) fn runtime_view(&self) -> &Arc<dyn RuntimeView> {
        &self.runtime_view
    }

    /// 借用服务视图应用层实例。
    pub(crate) fn service_app(&self) -> &ServiceApplication {
        &self.service_app
    }

    /// 借用服务发现源应用层实例。
    pub(crate) fn discovery_app(&self) -> &DiscoveryApplication {
        &self.discovery_app
    }

    /// 借用 MCP 服务配置应用层实例。
    pub(crate) fn mcp_app(&self) -> &McpApplication {
        &self.mcp_app
    }

    /// 借用证书配置应用层实例。
    pub(crate) fn certificate_app(&self) -> &CertificateApplication {
        &self.certificate_app
    }

    /// 借用路由配置应用层实例。
    pub(crate) fn route_app(&self) -> &RouteApplication {
        &self.route_app
    }

    /// 借用域名配置应用层实例。
    pub(crate) fn domain_app(&self) -> &DomainApplication {
        &self.domain_app
    }

    /// 借用全局插件配置应用层实例。
    pub(crate) fn plugin_app(&self) -> &PluginApplication {
        &self.plugin_app
    }

    /// 借用用户管理应用层实例。
    pub(crate) fn user_app(&self) -> &UserApplication {
        &self.user_app
    }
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

// ==================== 6. 实现 Pingora 的 Service 生命周期接口 ====================

pub struct ConsoleService {
    runtime: Arc<Gateway>,
    config_store_handle: ConfigStoreHandle,
    shutdown_token: CancellationToken,
    system_info: SystemInfo,
    database: AdminDatabaseConfig,
    node_token: String,
    jwt_secret: String,
    /// 可选 TLS 证书/私钥 PEM 路径:配置后控制台以 HTTPS 监听
    tls_cert: Option<String>,
    tls_key: Option<String>,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

/// 嵌入式控制台服务构造参数。
pub struct ConsoleServiceConfig {
    pub runtime: Arc<Gateway>,
    pub config_store_handle: ConfigStoreHandle,
    pub shutdown_token: CancellationToken,
    pub system_info: SystemInfo,
    pub database: AdminDatabaseConfig,
    pub node_token: String,
    pub jwt_secret: String,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub background_threads: usize,
}

impl ConsoleService {
    pub fn new(config: ConsoleServiceConfig) -> Self {
        Self {
            runtime: config.runtime,
            config_store_handle: config.config_store_handle,
            shutdown_token: config.shutdown_token,
            system_info: config.system_info,
            database: config.database,
            node_token: config.node_token,
            jwt_secret: config.jwt_secret,
            tls_cert: config.tls_cert,
            tls_key: config.tls_key,
            background_threads: config.background_threads,
        }
    }

    async fn run_once(
        &self,
        store: Arc<dyn ConfigStore>,
        shutdown_token: CancellationToken,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let admin_store: Arc<dyn AdminStore> =
            Arc::new(MysqlAdminStore::new(&self.database).await?);
        let metrics = Arc::new(ConsoleMetrics::try_new()?);
        let system_info = Arc::new(self.system_info.clone());
        let runtime_view: Arc<dyn RuntimeView> = Arc::new(
            LocalRuntimeView::new(self.runtime.clone(), store.clone(), system_info.clone())
                .with_console_metrics(metrics.clone()),
        );
        let (_, service_port) = system_info.gateway_listen_info();
        let local_ip = local_node_ip();
        let node_id = std::net::SocketAddr::new(local_ip, service_port).to_string();
        let local_node = NodeRegistration {
            node_id,
            api_url: format!(
                "http://{}",
                std::net::SocketAddr::new(local_ip, system_info.observability.port)
            ),
            version: system_info.version.clone(),
            started_at: system_info.started_at_ms,
            metadata: String::new(),
        };
        server::start_console_server(server::ConsoleServerParams {
            config_store: store,
            admin_store,
            runtime_view,
            system_info: (*system_info).clone(),
            metrics,
            jwt_secret: self.jwt_secret.clone(),
            tls_cert: self.tls_cert.clone(),
            tls_key: self.tls_key.clone(),
            node_token: self.node_token.clone(),
            console_mode: ConsoleMode::Embedded,
            local_node: Some(local_node),
            shutdown_token,
        })
        .await
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for ConsoleService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("控制台集成服务已启动，等待网关动态配置就绪...");
        let store = tokio::select! {
            store = self.config_store_handle.wait() => store,
            _ = shutdown.changed() => {
                log::info!("控制台服务在等待配置期间收到 Pingora 停机信号，退出");
                return;
            }
            _ = self.shutdown_token.cancelled() => {
                log::info!("控制台服务在等待配置期间收到控制面故障取消信号，退出");
                return;
            }
        };

        log::info!(
            "网关动态配置已就绪，正在拉起嵌入式控制台网页与API服务 (端口: {})...",
            self.system_info.console_port
        );

        // 将 Pingora 停机信号桥接到子级取消令牌，使内部 axum / axum_server
        // 统一走优雅停机路径，避免外层 select! 直接 drop 服务 Future 导致在途请求中断。
        let service_shutdown = self.shutdown_token.child_token();
        let bridge_token = service_shutdown.clone();
        let mut pingora_shutdown = shutdown.clone();
        let shutdown_bridge = tokio::spawn(async move {
            tokio::select! {
                _ = pingora_shutdown.changed() => {
                    log::info!("控制台服务收到 Pingora 优雅停机信号，正在通知 HTTP 服务平滑退出");
                    bridge_token.cancel();
                }
                _ = bridge_token.cancelled() => {}
            }
        });

        // 运行期异常退出后循环重启(带退避):控制台是管理面,一次 bind/serve
        // 失败就永久下线会让运维失去全部管理入口,直至进程重启。
        let mut retry_delay = std::time::Duration::from_secs(1);
        loop {
            match self.run_once(store.clone(), service_shutdown.clone()).await {
                Ok(()) => {
                    log::info!("控制台服务正常退出");
                    break;
                }
                Err(e) => {
                    if service_shutdown.is_cancelled() {
                        log::info!("控制台服务在停机阶段退出: {:?}", e);
                        break;
                    }
                    log::error!(
                        "控制台服务异常退出,{} 秒后重启: {:?}",
                        retry_delay.as_secs(),
                        e
                    );
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(retry_delay) => {}
                _ = service_shutdown.cancelled() => {
                    log::info!("控制台服务退避等待期间收到停机信号，正在退出");
                    break;
                }
            }
            // 退避封顶 30s:持续失败的场景下日志/重试频率收敛
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
        }

        service_shutdown.cancel();
        let _ = shutdown_bridge.await;
    }

    fn name(&self) -> &str {
        "ConsoleService"
    }

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}

/// 推导本机对外通信 IP；无法确定路由时回退回环地址。
fn local_node_ip() -> std::net::IpAddr {
    crate::runtime::detect_local_ip_for_ip(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)),
        9,
    )
    .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}
