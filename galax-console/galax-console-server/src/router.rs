use std::sync::Arc;

use axum::{
    Router,
    middleware::from_fn_with_state,
    routing::{delete, get, post, put},
};
use tower_http::cors::CorsLayer;

use crate::handlers::*;
use crate::service::AppState;
use crate::static_files::setup_frontend_routing;

/// 构建控制台后台 API 路由及前端静态资源服务。
///
/// 将公开路由（登录、首次初始化）与受保护路由（需 JWT 鉴权）分组，
/// 用户管理路由额外要求 admin 角色。注入全局 AppState 并套用 CORS 跨域层
/// 与嵌入式前端 SPA 路由。
pub fn build_app_router(state: Arc<AppState>) -> Router {
    // 登录与首次初始化为公开路由，不经过认证中间件
    let public_router = Router::new()
        .route("/setup/status", get(setup_status_handler))
        .route("/setup/init", post(setup_init_handler))
        .route("/session/login", post(login_handler));

    // 用户管理与证书管理路由:需 admin 角色。
    // 证书含 TLS 私钥,属最敏感资源,即使普通 user 角色也不得读取;
    // 且 cert 字段若被当作文件路径读取会构成任意文件存在性 oracle。
    let admin_router = Router::new()
        .route("/users", get(list_users).post(create_user))
        .route("/users/:username", put(update_user).delete(delete_user))
        .route(
            "/tls-certificates",
            get(get_tls_certificates).post(create_tls_certificate),
        )
        .route("/tls-certificates/:id", delete(delete_tls_certificate))
        .route("/system/info", get(system_info_handler))
        .route("/system/metrics", get(metrics_handler))
        .layer(from_fn_with_state(state.clone(), require_admin));

    // 数据面与控制面 CRUD 接口需经过认证中间件拦截
    let protected_router = Router::new()
        .route("/session/logout", post(logout_handler))
        .route("/user/info", get(user_info_handler))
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
            "/mcp/services",
            get(get_mcp_services).post(create_mcp_service),
        )
        .route(
            "/mcp/services/:id",
            put(update_mcp_service).delete(delete_mcp_service),
        )
        .route("/mcp/services/:id/tools", get(get_mcp_service_tools))
        .merge(admin_router)
        .layer(from_fn_with_state(state.clone(), auth_middleware));

    let api_router = Router::new()
        .merge(public_router)
        .merge(protected_router)
        .with_state(state);

    let cors = CorsLayer::permissive();
    let app = Router::new().nest("/api", api_router).layer(cors);

    setup_frontend_routing(app)
}
