use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;

use galax_common::{PortInfo, SystemInfo, SystemMetrics, paths};
use galax_config::{CachedConfigStore, ConfigRuntime, FileConfigStore};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation};
use tempfile::{TempDir, tempdir};

use super::*;
use crate::admin::{AdminStore, NodeRegistration, NodeRegistryStore, memory::MemoryAdminStore};
use crate::application::security::now_secs_i64;
use crate::runtime::NodeRuntimeClient;
use crate::server::{AppStateInit, ConsoleMetrics};

async fn spawn_test_console() -> (TempDir, SocketAddr, tokio::task::JoinHandle<()>) {
    let dir = tempdir().expect("临时目录应创建成功");
    let path = dir.path().join("gateway-dynamic.yaml");
    fs::write(&path, "{}\n").expect("测试配置应写入成功");
    let backend = Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
    let source = Arc::new(backend.change_source());
    let config_store: Arc<dyn ConfigRuntime> = CachedConfigStore::new(backend, source)
        .await
        .expect("测试快照配置仓库应创建成功");
    let secret = b"0123456789abcdef0123456789abcdef";
    let mut jwt_validation = Validation::new(Algorithm::HS256);
    jwt_validation.validate_nbf = true;
    jwt_validation.set_required_spec_claims(&["exp", "sub"]);
    let system_info = Arc::new(SystemInfo {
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
    let memory_admin_store = Arc::new(MemoryAdminStore::new());
    let node_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("模拟节点端口应绑定成功");
    let node_addr = node_listener.local_addr().expect("应能读取模拟节点地址");
    let mock_system_info = (*system_info).clone();
    let node_app = Router::new()
        .route(
            paths::SYSTEM_INFO,
            get(move || {
                let info = mock_system_info.clone();
                async move { Json(info) }
            }),
        )
        .route(
            paths::METRICS,
            get(|| async { Json(SystemMetrics::default()) }),
        )
        .route(
            paths::SERVICE_NAMES,
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            paths::SERVICES,
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            paths::DISCOVERY_ACTIVE,
            get(|| async { Json(Vec::<String>::new()) }),
        )
        .route(
            paths::MCP_RUNTIME,
            get(|| async { Json(Vec::<serde_json::Value>::new()) }),
        )
        .route(
            paths::CONFIG_APPLY_STATUS,
            get(|| async {
                Json(serde_json::json!({
                    "state": "failed",
                    "lifecycle": "ready",
                    "activeGeneration": 4,
                    "activeRevision": 3,
                    "desiredRevision": 5,
                    "activeRoutesCount": 2,
                    "activeStaticSites": [{
                        "id": "web",
                        "configuredRoot": "./dist",
                        "resolvedRoot": "/data/dist"
                    }],
                    "lastAttemptRevision": 5,
                    "lastSuccessRevision": 3,
                    "lastSuccessGeneration": 4,
                    "lastSuccessAtMs": 1_700_000_000_000_i64,
                    "failureCount": 2,
                    "pendingDimensions": ["StaticSites"],
                    "lastFailure": {
                        "category": "static_site_root_not_found",
                        "message": "静态站点 [demo] 的 root 目录 [/data/missing] 不存在",
                        "attemptedRevision": 5,
                        "occurredAtMs": 1_700_000_001_000_i64,
                        "entities": [{
                            "entityType": "static_site",
                            "entityId": "demo",
                            "reason": "root 目录不存在",
                            "detail": "/data/missing"
                        }]
                    }
                }))
            }),
        );
    let _node_server = tokio::spawn(async move {
        let _ = axum::serve(node_listener, node_app).await;
    });
    let now = now_secs_i64();
    memory_admin_store
        .upsert_node_heartbeat(
            NodeRegistration {
                node_id: "mock-node".to_string(),
                api_url: format!("http://{node_addr}"),
                version: "0.7.0-test".to_string(),
                started_at: 1,
                metadata: String::new(),
            },
            now,
        )
        .await
        .expect("注册模拟节点心跳应成功");
    let node_store: Arc<dyn NodeRegistryStore> = memory_admin_store.clone();
    let admin_store: Arc<dyn AdminStore> = memory_admin_store;
    let runtime_client = Arc::new(
        NodeRuntimeClient::new(node_store, "test-node-token".to_string().into())
            .expect("构造节点运行态客户端应成功"),
    );
    let state = Arc::new(AppState::new(AppStateInit {
        config_store,
        admin_store,
        runtime_client,
        system_info,
        metrics: Arc::new(ConsoleMetrics::try_new().expect("测试指标应创建成功")),
        jwt_encoding_key: EncodingKey::from_secret(secret).expect("编码密钥应创建成功"),
        jwt_decoding_key: DecodingKey::from_secret(secret).expect("解码密钥应创建成功"),
        jwt_validation,
        node_token: "test-node-token".to_string().into(),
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

/// 初始化管理员并创建普通用户登录，返回 `(admin_token, user_token)`。
async fn create_admin_and_user_tokens(base: &str, client: &reqwest::Client) -> (String, String) {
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
    (admin_token, user_token)
}

#[path = "tests/static_sites.rs"]
mod static_sites;

#[tokio::test]
async fn console_json_extractor_rejections_use_unified_api_response() {
    let (_dir, addr, server_handle) = spawn_test_console().await;
    let base = format!("http://{addr}/api");
    let client = reqwest::Client::new();
    let (admin_token, _) = create_admin_and_user_tokens(&base, &client).await;

    let resp = client
        .post(format!("{base}/routes"))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({
            "id": "bad",
            "uri": "lb://svc",
            "unknown_field_probe": true
        }))
        .send()
        .await
        .expect("非法 JSON 载荷请求应完成");
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.contains("application/json"),
        "错误响应必须为 JSON，实际: {content_type}"
    );
    let body: serde_json::Value = resp.json().await.expect("错误响应应为统一 JSON 结构");
    assert_eq!(body["code"], 422);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("请求体格式非法") && msg.contains("unknown field")),
        "错误信息应包含具体反序列化原因: {body}"
    );

    server_handle.abort();
}

#[tokio::test]
async fn console_plugin_mutations_enforce_admin_for_security_sensitive_plugins() {
    let (_dir, addr, server_handle) = spawn_test_console().await;
    let base = format!("http://{addr}/api");
    let client = reqwest::Client::new();
    let (admin_token, user_token) = create_admin_and_user_tokens(&base, &client).await;

    // 1. 普通用户不得修改全局插件（全局插件影响所有路由）
    let disable_jwt = serde_json::json!({ "enabled": false, "configYaml": "" });
    assert_eq!(
        client
            .put(format!("{base}/global-plugins/Jwt"))
            .bearer_auth(&user_token)
            .json(&disable_jwt)
            .send()
            .await
            .expect("全局插件请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .put(format!("{base}/global-plugins/Jwt"))
            .bearer_auth(&admin_token)
            .json(&disable_jwt)
            .send()
            .await
            .expect("管理员全局插件请求应完成")
            .status(),
        StatusCode::OK
    );

    // 2. 普通用户创建路由时不得内嵌认证/安全敏感插件
    let sensitive_route = serde_json::json!({
        "id": "protected-route",
        "uri": "http://127.0.0.1:8080",
        "predicates": { "path": ["/protected/**"] },
        "plugins": [{
            "name": "Jwt",
            "order": 0,
            "args": { "secret": "0123456789abcdef0123456789abcdef" }
        }]
    });
    assert_eq!(
        client
            .post(format!("{base}/routes"))
            .bearer_auth(&user_token)
            .json(&sensitive_route)
            .send()
            .await
            .expect("敏感插件路由创建请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );

    // 3. 普通用户可创建不含敏感插件的路由，但不能修改该路由的敏感插件
    let route_payload = serde_json::json!({
        "id": "user-route",
        "uri": "http://127.0.0.1:8080",
        "predicates": { "path": ["/user/**"] }
    });
    assert_eq!(
        client
            .post(format!("{base}/routes"))
            .bearer_auth(&user_token)
            .json(&route_payload)
            .send()
            .await
            .expect("普通路由创建请求应完成")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .put(format!("{base}/routes/user-route/plugins/Jwt"))
            .bearer_auth(&user_token)
            .json(&serde_json::json!({
                "enabled": false,
                "configYaml": ""
            }))
            .send()
            .await
            .expect("路由敏感插件请求应完成")
            .status(),
        StatusCode::FORBIDDEN
    );

    // 4. 普通用户可修改非安全敏感插件，但管理员仍保留敏感插件修改权限
    let header_payload = serde_json::json!({
        "enabled": true,
        "configYaml": "{\"rules\":[{\"action\":\"add\",\"target\":\"request\",\"name\":\"X-Test\",\"value\":\"1\"}]}"
    });
    assert_eq!(
        client
            .put(format!("{base}/routes/user-route/plugins/Header"))
            .bearer_auth(&user_token)
            .json(&header_payload)
            .send()
            .await
            .expect("普通插件更新请求应完成")
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .put(format!("{base}/routes/user-route/plugins/Header"))
            .bearer_auth(&user_token)
            .json(&serde_json::json!({
                "enabled": false,
                "configYaml": "invalid: [unterminated"
            }))
            .send()
            .await
            .expect("禁用路由插件请求应完成")
            .status(),
        StatusCode::OK,
        "禁用插件时不应解析 YAML，避免非法存量配置无法停用"
    );
    assert_eq!(
        client
            .put(format!("{base}/routes/user-route/plugins/Jwt"))
            .bearer_auth(&admin_token)
            .json(&serde_json::json!({ "enabled": false, "configYaml": "" }))
            .send()
            .await
            .expect("管理员路由敏感插件请求应完成")
            .status(),
        StatusCode::OK
    );

    server_handle.abort();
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

    // 2. 初始化管理员并创建普通用户登录获取双角色 token
    let (admin_token, user_token) = create_admin_and_user_tokens(&base, &client).await;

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

    // 6.1 运行时只读视图：系统信息、指标与服务列表通过节点 HTTP 接口聚合
    let info_resp = client
        .get(format!("{base}/system/info"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("系统信息请求应完成");
    assert_eq!(info_resp.status(), StatusCode::OK);
    let info_json: serde_json::Value = info_resp.json().await.expect("系统信息应为 JSON");
    assert_eq!(info_json["data"]["version"], "0.7.0-test");
    let metrics_resp = client
        .get(format!("{base}/system/metrics"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("指标请求应完成");
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_json: serde_json::Value = metrics_resp.json().await.expect("指标应为 JSON");
    assert!(metrics_json["data"].get("routesCount").is_some());

    // 6.2 配置生效状态按角色投影：普通用户仅获得脱敏摘要，管理员获得完整站点与实体明细
    let user_status_resp = client
        .get(format!("{base}/system/config-status"))
        .bearer_auth(&user_token)
        .send()
        .await
        .expect("配置生效状态请求应完成");
    assert_eq!(user_status_resp.status(), StatusCode::OK);
    let user_status_json: serde_json::Value = user_status_resp
        .json()
        .await
        .expect("配置生效状态应为 JSON");
    let user_nodes = user_status_json["data"]["nodes"]
        .as_array()
        .expect("配置生效状态应包含节点列表");
    assert_eq!(user_nodes.len(), 1);
    assert_eq!(user_nodes[0]["nodeId"], "mock-node");
    assert_eq!(user_nodes[0]["status"]["state"], "failed");
    assert_eq!(user_nodes[0]["status"]["activeGeneration"], 4);
    assert_eq!(user_nodes[0]["status"]["lastSuccessRevision"], 3);
    assert!(
        user_nodes[0]["status"].get("activeStaticSites").is_none(),
        "普通用户不得看到静态站点 root 路径"
    );
    assert_eq!(
        user_nodes[0]["status"]["lastFailure"]["message"],
        "静态站点 root 目录不存在"
    );
    assert!(
        user_nodes[0]["status"]["lastFailure"]
            .get("entities")
            .is_none(),
        "普通用户不得看到失败实体级明细"
    );
    assert!(
        !user_status_json.to_string().contains("/data/dist")
            && !user_status_json.to_string().contains("/data/missing"),
        "普通用户响应不得包含敏感宿主机路径"
    );

    let admin_status_resp = client
        .get(format!("{base}/system/config-status"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("管理员配置生效状态请求应完成");
    assert_eq!(admin_status_resp.status(), StatusCode::OK);
    let admin_status_json: serde_json::Value = admin_status_resp
        .json()
        .await
        .expect("管理员配置生效状态应为 JSON");
    let admin_nodes = admin_status_json["data"]["nodes"]
        .as_array()
        .expect("管理员配置生效状态应包含节点列表");
    assert_eq!(
        admin_nodes[0]["status"]["activeStaticSites"][0]["resolvedRoot"],
        "/data/dist"
    );
    assert_eq!(
        admin_nodes[0]["status"]["lastFailure"]["entities"][0]["entityId"],
        "demo"
    );
    assert_eq!(
        admin_nodes[0]["status"]["lastFailure"]["entities"][0]["detail"],
        "/data/missing"
    );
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
    let filtered_audit_resp = client
        .get(format!(
            "{base}/audit-logs?limit=20&username=alice&action=config_change&method=POST&status=success&start_at=1&end_at=4102444800"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("多维筛选审计日志请求应完成");
    assert_eq!(filtered_audit_resp.status(), StatusCode::OK);
    let filtered_audit_json: serde_json::Value = filtered_audit_resp
        .json()
        .await
        .expect("筛选后审计日志应为 JSON");
    let filtered_logs = filtered_audit_json["data"]
        .as_array()
        .expect("筛选后审计日志应为数组");
    assert!(
        !filtered_logs.is_empty()
            && filtered_logs
                .iter()
                .all(|log| log["username"] == "alice" && log["method"] == "POST"),
        "多维筛选应仅返回匹配记录: {filtered_logs:?}"
    );
    assert_eq!(
        client
            .get(format!("{base}/audit-logs?status=invalid"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("非法 status 请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!("{base}/audit-logs?start_at=200&end_at=100"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("非法时间范围请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );

    // 8. 节点注册心跳与节点列表
    let heartbeat_body = serde_json::json!({
        "ip": "10.0.0.11",
        "servicePort": 8000,
        "observabilityPort": 9100,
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
    assert!(nodes.iter().any(|node| node["nodeId"] == "10.0.0.11:8000"
        && node["online"] == true
        && node["apiUrl"] == "http://10.0.0.11:9100"));
    assert_eq!(
        client
            .get(format!("{base}/nodes/overview"))
            .bearer_auth(&user_token)
            .send()
            .await
            .expect("普通用户访问节点概览应完成")
            .status(),
        StatusCode::FORBIDDEN
    );
    let overview_resp = client
        .get(format!("{base}/nodes/overview"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("节点概览请求应完成");
    assert_eq!(overview_resp.status(), StatusCode::OK);
    let overview_json: serde_json::Value = overview_resp.json().await.expect("节点概览应为 JSON");
    assert!(
        overview_json["data"]["summary"]["totalNodes"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    let overview_nodes = overview_json["data"]["nodes"]
        .as_array()
        .expect("节点概览 nodes 应为数组");
    assert!(
        overview_nodes
            .iter()
            .any(|node| node["nodeId"] == "10.0.0.11:8000"
                && node["configSyncState"].is_string()
                && node.get("configStatus").is_some()
                && node.get("configError").is_some())
    );

    // 8.1 缺少或非法 ip 的心跳必须拒绝
    let missing_ip_heartbeat = serde_json::json!({
        "servicePort": 8100,
        "observabilityPort": 9200,
        "version": "1.0.0",
        "startedAt": 1,
        "metadata": ""
    });
    assert_eq!(
        client
            .post(format!("{base}/internal/nodes/heartbeat"))
            .header("x-galax-node-token", "test-node-token")
            .json(&missing_ip_heartbeat)
            .send()
            .await
            .expect("缺少 IP 的心跳请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );
    let invalid_ip_heartbeat = serde_json::json!({
        "ip": "not-an-ip",
        "servicePort": 8100,
        "observabilityPort": 9200,
        "version": "1.0.0",
        "startedAt": 1,
        "metadata": ""
    });
    assert_eq!(
        client
            .post(format!("{base}/internal/nodes/heartbeat"))
            .header("x-galax-node-token", "test-node-token")
            .json(&invalid_ip_heartbeat)
            .send()
            .await
            .expect("非法 IP 心跳请求应完成")
            .status(),
        StatusCode::BAD_REQUEST
    );
    for blocked_ip in ["127.0.0.1", "169.254.169.254", "::1", "64:ff9b::a9fe:a9fe"] {
        let blocked_heartbeat = serde_json::json!({
            "ip": blocked_ip,
            "servicePort": 8100,
            "observabilityPort": 9200,
            "version": "1.0.0",
            "startedAt": 1,
            "metadata": ""
        });
        assert_eq!(
            client
                .post(format!("{base}/internal/nodes/heartbeat"))
                .header("x-galax-node-token", "test-node-token")
                .json(&blocked_heartbeat)
                .send()
                .await
                .expect("危险 IP 心跳请求应完成")
                .status(),
            StatusCode::BAD_REQUEST,
            "心跳不得注册 SSRF 目标地址 {blocked_ip}"
        );
    }

    let options_resp = client
        .get(format!("{base}/nodes/options"))
        .bearer_auth(&user_token)
        .send()
        .await
        .expect("节点选项请求应完成");
    assert_eq!(options_resp.status(), StatusCode::OK);
    let options_json: serde_json::Value = options_resp.json().await.expect("节点选项应为 JSON");
    assert!(
        options_json["data"]["nodes"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["nodeId"] == "10.0.0.11:8000"))
    );
    assert_eq!(
        client
            .get(format!("{base}/system/metrics?node_id=cluster"))
            .bearer_auth(&admin_token)
            .send()
            .await
            .expect("集群指标请求应完成")
            .status(),
        StatusCode::OK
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
