//! 嵌入式控制台服务：以 Pingora 内部 Service 形态运行在网关进程内。

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use galax_config::{AdminDatabaseConfig, ConfigRuntime};
use galax_console_contracts::{PluginCatalog, RuntimeView, SystemInfo, detect_local_ip_for_ip};
use galax_console_server::{
    ConsoleMetrics, ConsoleMode, ConsoleServeConfig, LocalNodeIdentity, serve_console,
};
use galax_core::Gateway;
use galax_node_runtime::LocalRuntimeView;
use tokio_util::sync::CancellationToken;

/// 嵌入式控制台服务构造参数。
pub struct ConsoleServiceConfig {
    pub runtime: Arc<Gateway>,
    pub config_store_handle: galax_config::ConfigStoreHandle,
    pub shutdown_token: CancellationToken,
    pub system_info: SystemInfo,
    pub database: AdminDatabaseConfig,
    pub node_token: String,
    pub plugin_catalog: Arc<dyn PluginCatalog>,
    pub jwt_secret: String,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub background_threads: usize,
}

/// 嵌入式控制台 Pingora Service。
pub struct ConsoleService {
    runtime: Arc<Gateway>,
    config_store_handle: galax_config::ConfigStoreHandle,
    shutdown_token: CancellationToken,
    system_info: SystemInfo,
    database: AdminDatabaseConfig,
    node_token: String,
    plugin_catalog: Arc<dyn PluginCatalog>,
    jwt_secret: String,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    background_threads: usize,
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
            plugin_catalog: config.plugin_catalog,
            jwt_secret: config.jwt_secret,
            tls_cert: config.tls_cert,
            tls_key: config.tls_key,
            background_threads: config.background_threads,
        }
    }

    async fn run_once(
        &self,
        store: Arc<dyn ConfigRuntime>,
        shutdown_token: CancellationToken,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let metrics = Arc::new(ConsoleMetrics::try_new()?);
        let metrics_for_view = metrics.clone();
        let runtime_view: Arc<dyn RuntimeView> = Arc::new(
            LocalRuntimeView::new(
                self.runtime.clone(),
                store.clone(),
                Arc::new(self.system_info.clone()),
            )
            .with_extra_metrics(move || metrics_for_view.gather()),
        );
        let (_, service_port) = self.system_info.gateway_listen_info();
        let local_ip = local_node_ip();
        let local_node = LocalNodeIdentity {
            ip: local_ip,
            service_port,
            observability_port: self.system_info.observability.port,
            version: self.system_info.version.clone(),
            started_at: self.system_info.started_at_ms,
            metadata: String::new(),
        };
        serve_console(ConsoleServeConfig {
            config_store: store,
            runtime_view,
            system_info: self.system_info.clone(),
            database: self.database.clone(),
            metrics,
            jwt_secret: self.jwt_secret.clone(),
            tls_cert: self.tls_cert.clone(),
            tls_key: self.tls_key.clone(),
            node_token: self.node_token.clone(),
            plugin_catalog: self.plugin_catalog.clone(),
            console_mode: ConsoleMode::Embedded,
            local_node: Some(local_node),
            shutdown_token,
        })
        .await
    }
}

/// 推导本机对外通信 IP；无法确定路由时回退回环地址。
fn local_node_ip() -> IpAddr {
    detect_local_ip_for_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9)
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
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
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
        }

        service_shutdown.cancel();
        let _ = shutdown_bridge.await;
    }

    fn name(&self) -> &str {
        "ConsoleService"
    }

    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
