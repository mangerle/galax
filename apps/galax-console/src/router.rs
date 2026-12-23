use std::sync::Arc;

use axum::{
    Json, Router,
    http::StatusCode,
    middleware::{from_fn, from_fn_with_state},
    response::IntoResponse,
    routing::{delete, get, post, put},
};

use crate::handlers::*;
use crate::server::{ApiResponse, AppState};
use crate::static_files::setup_frontend_routing;

/// /api 前缀下未匹配任何路由的 fallback:返回 404 JSON。
///
/// 与 SPA fallback 分离:未匹配的 /api/** 若落入 SPA fallback 会返回
/// index.html(200),前端拿到 HTML 当 JSON 解析失败,且掩盖 API 拼写错误;
/// 嵌套路由的 fallback 只作用于 /api 前缀之下的请求,不影响前端页面路由。
async fn api_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ApiResponse {
            code: 404,
            data: (),
            message: "接口不存在".to_string(),
        }),
    )
}

/// 安全响应头中间件:防点击劫持(X-Frame-Options)与 MIME 嗅探(X-Content-Type-Options)。
async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        http::header::X_FRAME_OPTIONS,
        http::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        http::header::X_CONTENT_TYPE_OPTIONS,
        http::HeaderValue::from_static("nosniff"),
    );
    response
}

/// 构建控制台后台 API 路由及前端静态资源服务。
///
/// 将公开路由（登录、首次初始化）与受保护路由（需 JWT 鉴权）分组，
/// 用户管理/证书管理/系统信息路由额外要求 admin 角色。前端与 API 同源部署,
/// 无需 CORS;安全响应头 layer 施加于全部端点(含 SPA fallback)。
pub fn build_app_router(state: Arc<AppState>) -> Router {
    // 登录与首次初始化为公开路由，不经过认证中间件
    let public_router = Router::new()
        .route("/setup/status", get(setup_status_handler))
        .route("/setup/init", post(setup_init_handler))
        .route("/session/login", post(login_handler))
        .route("/internal/nodes/heartbeat", post(node_heartbeat_handler));

    // 用户管理、证书管理与服务发现源路由:需 admin 角色。
    // 证书含 TLS 私钥,属最敏感资源,即使普通 user 角色也不得读取;
    // 且 cert 字段若被当作文件路径读取会构成任意文件存在性 oracle。
    // 发现源定义「实例数据从哪里来」:user 角色可改写 server_addr/username/
    // password 即构成实例投毒(Nacos 指向攻击者控制端,流量被劫持)或凭据
    // 破坏(注册中心故障),与证书同级的基础设施敏感配置,必须收归 admin。
    let admin_router = Router::new()
        .route("/users", get(list_users).post(create_user))
        .route("/users/{username}", put(update_user).delete(delete_user))
        .route("/audit-logs", get(list_audit_logs_handler))
        .route("/nodes", get(list_nodes_handler))
        .route("/nodes/overview", get(nodes_overview_handler))
        .route(
            "/tls-certificates",
            get(get_tls_certificates).post(create_tls_certificate),
        )
        .route(
            "/tls-certificates/{id}",
            put(update_tls_certificate).delete(delete_tls_certificate),
        )
        .route(
            "/tls-certificates/acme/renewal-status",
            get(get_tls_acme_renewal_status),
        )
        .route(
            "/tls-certificates/acme/issue",
            post(issue_tls_acme_certificate),
        )
        .route(
            "/discovery-sources",
            get(list_discovery_sources).post(create_discovery_source),
        )
        .route(
            "/discovery-sources/{id}",
            put(update_discovery_source).delete(delete_discovery_source),
        )
        .route(
            "/discovery-sources/{id}/toggle",
            post(toggle_discovery_source),
        )
        .route(
            "/static-sites",
            get(get_static_sites).post(create_static_site),
        )
        .route(
            "/static-sites/{id}",
            put(update_static_site).delete(delete_static_site),
        )
        .route("/system/info", get(system_info_handler))
        // 实时流量透视可观测全集群请求路径、来源 IP 与未列入黑名单的请求头，必须收归 admin。
        .route("/traffic/tap", get(stream_traffic_tap))
        // gRPC Server Reflection 会由控制台主动发起出站 HTTP/2 连接，仅允许管理员使用。
        .route(
            "/grpc-transcode/reflect",
            post(reflect_grpc_transcode_upstream),
        )
        .layer(from_fn_with_state(state.clone(), require_admin));

    // 数据面与控制面 CRUD 接口及运行监控指标需经过认证中间件拦截
    let protected_router = Router::new()
        .route("/session/logout", post(logout_handler))
        .route("/user/info", get(user_info_handler))
        .route("/nodes/options", get(list_node_options_handler))
        .route("/user/password", put(change_own_password_handler))
        .route("/system/metrics", get(metrics_handler))
        .route("/system/config-status", get(config_status_handler))
        .route("/routes", get(get_routes).post(create_route))
        .route("/routes/{id}", put(update_route).delete(delete_route))
        .route("/routes/{id}/plugins", get(get_route_plugins))
        .route("/routes/{id}/plugins/{name}", put(update_route_plugin))
        .route("/services", get(get_services))
        .route("/services/names", get(get_service_names))
        .route("/services/{name}", put(update_service_config))
        .route("/services/{name}/config", delete(delete_service_config))
        .route("/global-plugins", get(get_global_plugins))
        .route("/global-plugins/{name}", put(update_global_plugin))
        .route("/plugins/rule-expr/test", post(test_rule_expr_sandbox))
        .route("/domains", get(get_domains).post(create_domain))
        .route("/domains/{name}", put(update_domain).delete(delete_domain))
        .route("/tls-certificates/names", get(get_tls_certificate_names))
        .route("/static-sites/names", get(get_static_site_names))
        .route(
            "/mcp/services",
            get(get_mcp_services).post(create_mcp_service),
        )
        .route(
            "/mcp/services/{id}",
            put(update_mcp_service).delete(delete_mcp_service),
        )
        .route("/mcp/services/{id}/tools", get(get_mcp_service_tools))
        .route(
            "/grpc-transcode",
            get(get_grpc_transcode_services).post(create_grpc_transcode_service),
        )
        .route(
            "/grpc-transcode/{id}",
            put(update_grpc_transcode_service).delete(delete_grpc_transcode_service),
        )
        .route(
            "/grpc-transcode/inspect",
            post(inspect_grpc_transcode_descriptor),
        )
        .merge(admin_router)
        .layer(from_fn_with_state(state.clone(), auth_middleware));

    let api_router = Router::new()
        .merge(public_router)
        .merge(protected_router)
        // 未匹配的 /api/** 请求由本 fallback 返回 404 JSON(而非被外层
        // SPA fallback 吞成 index.html);nest 语义下本 fallback 仅覆盖
        // /api 前缀内的请求,不影响前端页面路由
        .fallback(api_not_found)
        .with_state(state);

    // 前端与 API 同源部署(baseURL /api,生产由本服务 embed,开发经 Vite 同源代理),
    // 不需要 CORS;permissive 反射任意 Origin 会消除浏览器对 API 的跨域隔离,
    // 一旦 token 落入其他源即变成完整 CSRF + 响应读取通道,属纯防御减分项。
    let app = Router::new().nest("/api", api_router);

    // 安全头 layer 必须加在 setup_frontend_routing 的 fallback **之后**:
    // axum 的 fallback 端点注册会替换已被 layer 包裹的旧端点,若先 layer 再注册
    // fallback,index.html 与全部静态资源(前端 UI 本身)将不带安全头,
    // 点击劫持防护对主要攻击面失效。
    setup_frontend_routing(app).layer(from_fn(security_headers))
}

#[cfg(test)]
#[path = "router/tests.rs"]
mod tests;
