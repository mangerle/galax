use axum::{
    Router,
    routing::{delete, get, put},
};
use galax_config::ConfigSource;
use galax_core::Gateway;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::cors::CorsLayer;

use crate::handlers::*;
use crate::static_files::setup_frontend_routing;

// 系统共享状态，保护配置读写并指向统一的配置源
pub struct AppState {
    pub config_source: Arc<dyn ConfigSource>,
    pub static_config_path: PathBuf,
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
    config_source: Arc<dyn ConfigSource>,
    static_config_path: PathBuf,
    port: u16,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    log::info!("正在初始化控制台后台 API 并读取配置源...");

    let state = Arc::new(AppState {
        config_source,
        static_config_path,
    });

    let api_router = Router::new()
        .route("/session/login", get(login_handler).post(login_handler))
        .route("/user/info", get(user_info_handler))
        .route("/system/config", get(system_config_handler))
        .route("/routes", get(get_routes).post(create_route))
        .route("/routes/:id", put(update_route).delete(delete_route))
        .route("/routes/:id/plugins", get(get_route_plugins))
        .route("/routes/:id/plugins/:name", put(update_route_plugin))
        .route("/services", get(get_services))
        .route("/services/:name", put(update_service_config))
        .route("/global-plugins", get(get_global_plugins))
        .route("/global-plugins/:name", put(update_global_plugin))
        .route("/domains", get(get_domains).post(create_domain))
        .route("/domains/:name", delete(delete_domain))
        .route(
            "/tls-certificates",
            get(get_tls_certificates).post(create_tls_certificate),
        )
        .route("/tls-certificates/:id", delete(delete_tls_certificate))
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
    static_config_path: PathBuf,
    port: u16,
}

impl ConsoleService {
    pub fn new(gateway: Arc<Gateway>, static_config_path: PathBuf, port: u16) -> Self {
        Self {
            gateway,
            static_config_path,
            port,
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
        log::info!("控制台集成服务已启动，等待网关动态配置源就绪...");
        let source = loop {
            if let Some(src) = self.gateway.get_config_source() {
                break src;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        };

        log::info!(
            "网关动态配置源已就绪，正在拉起嵌入式控制台网页与API服务 (端口: {})...",
            self.port
        );

        tokio::select! {
            res = start_console_server(
                source,
                self.static_config_path.clone(),
                self.port,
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
