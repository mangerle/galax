use std::sync::Arc;

use axum::{
    Json, Router,
    http::StatusCode,
    middleware::{from_fn, from_fn_with_state},
    response::IntoResponse,
    routing::{delete, get, post, put},
};

use crate::handlers::*;
use crate::service::{ApiResponse, AppState};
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
        .route(
            "/tls-certificates",
            get(get_tls_certificates).post(create_tls_certificate),
        )
        .route(
            "/tls-certificates/{id}",
            put(update_tls_certificate).delete(delete_tls_certificate),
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
        .route("/system/info", get(system_info_handler))
        .layer(from_fn_with_state(state.clone(), require_admin));

    // 数据面与控制面 CRUD 接口及运行监控指标需经过认证中间件拦截
    let protected_router = Router::new()
        .route("/session/logout", post(logout_handler))
        .route("/user/info", get(user_info_handler))
        .route("/nodes/options", get(list_node_options_handler))
        .route("/user/password", put(change_own_password_handler))
        .route("/system/metrics", get(metrics_handler))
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
        .route("/domains", get(get_domains).post(create_domain))
        .route("/domains/{name}", put(update_domain).delete(delete_domain))
        .route("/tls-certificates/names", get(get_tls_certificate_names))
        .route(
            "/mcp/services",
            get(get_mcp_services).post(create_mcp_service),
        )
        .route(
            "/mcp/services/{id}",
            put(update_mcp_service).delete(delete_mcp_service),
        )
        .route("/mcp/services/{id}/tools", get(get_mcp_service_tools))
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
mod tests {
    use std::fs;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use galax_config::{ConfigStore, FileConfigStore};
    use galax_core::Gateway;
    use galax_lb::LoadBalancerRegistry;
    use galax_model::{RuntimeConfig, TimeoutConfig};
    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::admin::{AdminStore, memory::MemoryAdminStore};
    use crate::runtime::{LocalRuntimeView, RuntimeView};
    use crate::service::{AppStateInit, ConsoleMetrics, ConsoleMode, PortInfo, SystemInfo};

    async fn spawn_test_console() -> (TempDir, SocketAddr, tokio::task::JoinHandle<()>) {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let config_store: Arc<dyn ConfigStore> =
            Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
        let lb_registry = Arc::new(LoadBalancerRegistry::new(std::collections::HashMap::new()));
        let runtime = Arc::new(
            Gateway::new(
                lb_registry,
                RuntimeConfig::default(),
                TimeoutConfig::default(),
                None,
            )
            .expect("测试网关实例应创建成功"),
        );
        let secret = b"0123456789abcdef0123456789abcdef";
        let mut jwt_validation = Validation::new(Algorithm::HS256);
        jwt_validation.validate_nbf = true;
        jwt_validation.set_required_spec_claims(&["exp", "sub"]);
        let system_info = Arc::new(SystemInfo {
            node_id: "test-node".to_string(),
            node_api_url: "http://127.0.0.1:9090".to_string(),
            version: "0.7.0-test".to_string(),
            build_profile: "debug".to_string(),
            started_at_ms: 0,
            http: PortInfo {
                enabled: true,
                port: 8080,
            },
            tls: PortInfo {
                enabled: false,
                port: 8443,
            },
            observability: PortInfo {
                enabled: false,
                port: 9090,
            },
            console_port: 0,
            pingora_threads: Some(2),
            connect_timeout_secs: None,
            read_timeout_secs: None,
            write_timeout_secs: None,
            idle_timeout_secs: None,
            tcp_keepalive_idle_secs: None,
            tcp_keepalive_interval_secs: None,
            tcp_keepalive_count: None,
            dynamic_route: false,
            dynamic_config_type: "File".to_string(),
            dynamic_config_detail: "test.yaml".to_string(),
            discovery_types: vec![],
            log_level: "info".to_string(),
            log_format: "compact".to_string(),
        });
        let admin_store: Arc<dyn AdminStore> = Arc::new(MemoryAdminStore::new());
        let runtime_view: Arc<dyn RuntimeView> = Arc::new(LocalRuntimeView::new(
            runtime,
            config_store.clone(),
            system_info.clone(),
        ));
        let state = Arc::new(AppState::new(AppStateInit {
            config_store,
            admin_store,
            runtime_view,
            system_info,
            metrics: Arc::new(ConsoleMetrics::try_new().expect("测试指标应创建成功")),
            jwt_encoding_key: EncodingKey::from_secret(secret).expect("编码密钥应创建成功"),
            jwt_decoding_key: DecodingKey::from_secret(secret).expect("解码密钥应创建成功"),
            jwt_validation,
            node_token: "test-node-token".to_string(),
            console_mode: ConsoleMode::Embedded,
        }));
        let app = build_app_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("测试端口应绑定成功");
        let addr = listener.local_addr().expect("应能读取本地监听地址");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        (dir, addr, handle)
    }

    #[tokio::test]
    async fn console_router_enforces_auth_rbac_rest_and_security_headers() {
        let (_dir, addr, server_handle) = spawn_test_console().await;
        let base = format!("http://{addr}/api");
        let client = reqwest::Client::new();

        // 1. 公开接口状态与安全响应头校验
        let status_resp = client
            .get(format!("{base}/setup/status"))
            .send()
            .await
            .expect("setup/status 请求应成功");
        assert_eq!(status_resp.status(), StatusCode::OK);
        assert_eq!(
            status_resp
                .headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            status_resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let body: serde_json::Value = status_resp.json().await.expect("JSON 解析应成功");
        assert_eq!(body["data"]["initialized"], false);

        // 2. 首次初始化管理员并获取 admin JWT
        let init_resp = client
            .post(format!("{base}/setup/init"))
            .json(&serde_json::json!({
                "username": "admin",
                "password": "AdminPassword123"
            }))
            .send()
            .await
            .expect("setup/init 请求应成功");
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_json: serde_json::Value = init_resp.json().await.expect("初始化响应应为 JSON");
        let admin_token = init_json["data"]["token"]
            .as_str()
            .expect("初始化应签发 token")
            .to_string();

        // 3. 管理员创建普通用户并登录获取 user JWT
        let create_user_resp = client
            .post(format!("{base}/users"))
            .bearer_auth(&admin_token)
            .json(&serde_json::json!({
                "username": "alice",
                "password": "UserPassword123",
                "role": "user"
            }))
            .send()
            .await
            .expect("创建普通用户请求应成功");
        assert_eq!(create_user_resp.status(), StatusCode::CREATED);

        let login_resp = client
            .post(format!("{base}/session/login"))
            .json(&serde_json::json!({
                "username": "alice",
                "password": "UserPassword123",
                "remember": false
            }))
            .send()
            .await
            .expect("普通用户登录请求应成功");
        assert_eq!(login_resp.status(), StatusCode::OK);
        let login_json: serde_json::Value = login_resp.json().await.expect("登录响应应为 JSON");
        let user_token = login_json["data"]["token"]
            .as_str()
            .expect("登录应签发 token")
            .to_string();

        // 4. RBAC 边界：普通用户被拒绝访问 /users 与 /tls-certificates，但可安全访问轻量 /tls-certificates/names
        assert_eq!(
            client
                .get(format!("{base}/users"))
                .bearer_auth(&user_token)
                .send()
                .await
                .expect("请求应完成")
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .get(format!("{base}/tls-certificates"))
                .bearer_auth(&user_token)
                .send()
                .await
                .expect("请求应完成")
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .get(format!("{base}/tls-certificates/names"))
                .bearer_auth(&user_token)
                .send()
                .await
                .expect("请求应完成")
                .status(),
            StatusCode::OK
        );

        // 5. 严格 REST 语义：域名创建 201、重复 409、更新 200
        let domain_payload = serde_json::json!({
            "host": "app.example.com",
            "https_mode": "off",
            "certificate_id": null
        });
        assert_eq!(
            client
                .post(format!("{base}/domains"))
                .bearer_auth(&user_token)
                .json(&domain_payload)
                .send()
                .await
                .expect("创建域名请求应完成")
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(
            client
                .post(format!("{base}/domains"))
                .bearer_auth(&user_token)
                .json(&domain_payload)
                .send()
                .await
                .expect("重复创建域名请求应完成")
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            client
                .put(format!("{base}/domains/app.example.com"))
                .bearer_auth(&user_token)
                .json(&domain_payload)
                .send()
                .await
                .expect("更新域名请求应完成")
                .status(),
            StatusCode::OK
        );

        // 6. 发现源严格创建返回 201 Created，重名返回 409 Conflict
        let discovery_payload = serde_json::json!({
            "type": "Static",
            "id": "static-test",
            "enabled": true,
            "services": {
                "demo-svc": [
                    { "ip": "127.0.0.1", "port": 8081, "weight": 1 }
                ]
            }
        });
        assert_eq!(
            client
                .post(format!("{base}/discovery-sources"))
                .bearer_auth(&admin_token)
                .json(&discovery_payload)
                .send()
                .await
                .expect("创建发现源请求应完成")
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(
            client
                .post(format!("{base}/discovery-sources"))
                .bearer_auth(&admin_token)
                .json(&discovery_payload)
                .send()
                .await
                .expect("重复创建发现源请求应完成")
                .status(),
            StatusCode::CONFLICT
        );

        // 6.1 运行时只读视图：系统信息、指标与服务列表通过 RuntimeView 聚合
        let info_resp = client
            .get(format!("{base}/system/info"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("系统信息请求应完成");
        assert_eq!(info_resp.status(), StatusCode::OK);
        let info_json: serde_json::Value = info_resp.json().await.expect("系统信息应为 JSON");
        assert_eq!(info_json["data"]["nodeId"], "test-node");
        let metrics_resp = client
            .get(format!("{base}/system/metrics"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("指标请求应完成");
        assert_eq!(metrics_resp.status(), StatusCode::OK);
        let metrics_json: serde_json::Value = metrics_resp.json().await.expect("指标应为 JSON");
        assert!(metrics_json["data"].get("routesCount").is_some());
        let services_resp = client
            .get(format!("{base}/services"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("服务列表请求应完成");
        assert_eq!(services_resp.status(), StatusCode::OK);

        // 7. 审计日志：受保护写操作已落管理端审计日志，普通用户不可读
        assert_eq!(
            client
                .get(format!("{base}/audit-logs"))
                .bearer_auth(&user_token)
                .send()
                .await
                .expect("请求应完成")
                .status(),
            StatusCode::FORBIDDEN
        );
        let audit_resp = client
            .get(format!("{base}/audit-logs?limit=50"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("审计日志请求应完成");
        assert_eq!(audit_resp.status(), StatusCode::OK);
        let audit_json: serde_json::Value = audit_resp.json().await.expect("审计日志应为 JSON");
        let logs = audit_json["data"].as_array().expect("审计日志应为数组");
        assert!(
            logs.iter().any(|log| log["username"] == "admin"
                && log["action"]
                    .as_str()
                    .is_some_and(|action| action.starts_with("user_management:"))),
            "应记录管理员创建用户审计日志: {logs:?}"
        );
        assert!(
            logs.iter()
                .any(|log| log["username"] == "alice" && log["path"] == "/api/domains"),
            "应记录普通用户配置变更审计日志: {logs:?}"
        );

        // 8. 节点注册心跳与节点列表
        let heartbeat_body = serde_json::json!({
            "nodeId": "node-test",
            "name": "node-test",
            "apiUrl": "http://127.0.0.1:9090",
            "version": "1.0.0",
            "startedAt": 1,
            "metadata": ""
        });
        assert_eq!(
            client
                .post(format!("{base}/internal/nodes/heartbeat"))
                .json(&heartbeat_body)
                .send()
                .await
                .expect("心跳请求应完成")
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(format!("{base}/internal/nodes/heartbeat"))
                .header("x-galax-node-token", "test-node-token")
                .json(&heartbeat_body)
                .send()
                .await
                .expect("心跳请求应完成")
                .status(),
            StatusCode::OK
        );
        let nodes_resp = client
            .get(format!("{base}/nodes"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("节点列表请求应完成");
        assert_eq!(nodes_resp.status(), StatusCode::OK);
        let nodes_json: serde_json::Value = nodes_resp.json().await.expect("节点列表应为 JSON");
        let nodes = nodes_json["data"].as_array().expect("节点列表应为数组");
        assert!(
            nodes
                .iter()
                .any(|node| node["nodeId"] == "node-test" && node["online"] == true)
        );

        // 9. 未匹配 /api/** 返回 404 JSON
        let not_found_resp = client
            .get(format!("{base}/does-not-exist"))
            .send()
            .await
            .expect("404 请求应完成");
        assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);
        let nf_json: serde_json::Value = not_found_resp.json().await.expect("404 应返回 JSON");
        assert_eq!(nf_json["code"], 404);

        server_handle.abort();
    }
}
