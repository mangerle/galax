use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::{
    CertificatePayload, DomainPayload, FrontendRoute, PluginConfigPayload, RoutePluginPayload,
    ServiceConfigPayload, frontend_to_route_def, route_def_to_frontend,
};
use crate::service::{ApiResponse, AppState};

// ==================== API 路由处理器 ====================

pub async fn login_handler() -> impl IntoResponse {
    let user_info = serde_json::json!({
        "username": "admin",
        "displayName": "系统管理员",
        "type": "admin",
        "avatarUrl": "https://api.dicebear.com/7.x/bottts/svg?seed=Galax"
    });
    Json(ApiResponse::success(user_info))
}

pub async fn user_info_handler() -> impl IntoResponse {
    let user_info = serde_json::json!({
        "username": "admin",
        "displayName": "系统管理员",
        "type": "admin",
        "avatarUrl": "https://api.dicebear.com/7.x/bottts/svg?seed=Galax"
    });
    Json(ApiResponse::success(user_info))
}

// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ApiResponse::success((*state.system_info).clone()))
}

// 获取路由列表
pub async fn get_routes(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.config_source.load_config().await {
        Ok(config) => {
            let frontend_routes: Vec<FrontendRoute> =
                config.routes.iter().map(route_def_to_frontend).collect();
            (StatusCode::OK, Json(ApiResponse::success(frontend_routes))).into_response()
        }
        Err(e) => {
            log::error!("读取动态配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: Vec::<FrontendRoute>::new(),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

// 新建路由
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    if config.routes.iter().any(|r| r.id == payload.name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse {
                code: 400,
                data: (),
                message: format!("路由名称 [{}] 已存在", payload.name),
            }),
        )
            .into_response();
    }

    let route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse {
                    code: 400,
                    data: (),
                    message: err_msg,
                }),
            )
                .into_response();
        }
    };

    config.routes.push(route_def);

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功添加新路由 [{}]，已保存到配置源", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存动态配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存动态配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

// 更新路由
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let idx = match config.routes.iter().position(|r| r.id == route_id) {
        Some(i) => i,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiResponse {
                    code: 404,
                    data: (),
                    message: format!("未找到要修改的路由: {}", route_id),
                }),
            )
                .into_response();
        }
    };

    let mut route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse {
                    code: 400,
                    data: (),
                    message: err_msg,
                }),
            )
                .into_response();
        }
    };

    if let Some(existing_route) = config.routes.get(idx) {
        route_def.plugins = existing_route.plugins.clone();
        route_def.strip_prefix = existing_route.strip_prefix;
        route_def.strip_index = existing_route.strip_index;
        route_def.timeout = existing_route.timeout.clone();
    }

    config.routes[idx] = route_def;

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功修改路由 [{}]，已保存到配置源", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存动态配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存动态配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

// 删除路由
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let original_len = config.routes.len();
    config.routes.retain(|r| r.id != route_id);

    if config.routes.len() == original_len {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiResponse {
                code: 404,
                data: (),
                message: format!("未找到要删除的路由: {}", route_id),
            }),
        )
            .into_response();
    }

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功删除路由 [{}]，已保存到配置源", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存动态配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存动态配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

/// 获取指定路由的插件列表（返回所有内置可用插件 + 该路由已启用的回显）
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: Vec::<serde_json::Value>::new(),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    // 查找路由的已有插件配置
    let existing_plugins = config
        .routes
        .iter()
        .find(|r| r.id == route_id)
        .map(|r| r.plugins.clone())
        .unwrap_or_default();

    // 内置可用插件模板（同全局插件页，用于回显启用状态与参数）
    let built_in_names = vec![
        (
            "AddRequestHeader",
            "添加请求头 (AddRequestHeader)",
            "在请求向下游转发前，向请求中添加指定的 HTTP 请求头。",
            "traffic",
        ),
        (
            "AddResponseHeader",
            "添加响应头 (AddResponseHeader)",
            "向客户端返回的响应中添加指定的 HTTP 响应头。",
            "traffic",
        ),
        (
            "SetRequestHeader",
            "设置请求头 (SetRequestHeader)",
            "设置请求中指定的 HTTP 请求头，若存在则直接覆盖旧值。",
            "traffic",
        ),
        (
            "SetResponseHeader",
            "设置响应头 (SetResponseHeader)",
            "设置返回响应中指定的 HTTP 响应头，若存在则直接覆盖旧值。",
            "traffic",
        ),
        (
            "RemoveRequestHeader",
            "删除请求头 (RemoveRequestHeader)",
            "转发请求到下游前，在请求中删除指定的 HTTP 请求头。",
            "traffic",
        ),
        (
            "RemoveResponseHeader",
            "删除响应头 (RemoveResponseHeader)",
            "向客户端返回响应前，在响应体中删除指定的 HTTP 响应头。",
            "traffic",
        ),
        (
            "ApiSignature",
            "API 签名校验 (ApiSignature)",
            "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
            "auth",
        ),
        (
            "CircuitBreaker",
            "熔断降级 (CircuitBreaker)",
            "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
            "security",
        ),
        (
            "Cors",
            "跨域配置 (Cors)",
            "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
            "security",
        ),
        (
            "GrayRelease",
            "灰度发布 (GrayRelease)",
            "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
            "traffic",
        ),
        (
            "IPRestriction",
            "IP 访问控制 (IPRestriction)",
            "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
            "security",
        ),
        (
            "RateLimit",
            "限流保护 (RateLimit)",
            "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
            "traffic",
        ),
        (
            "Redirect",
            "协议重定向 (Redirect)",
            "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
            "traffic",
        ),
        (
            "RequestId",
            "链路唯一标识 (RequestId)",
            "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
            "security",
        ),
        (
            "RequestSizeLimit",
            "请求大小限制 (RequestSizeLimit)",
            "限制客户端允许上传的单次最大请求体字节大小，阻断大文件滥用。",
            "security",
        ),
    ];

    let mut response_plugins = Vec::new();
    for (name, title, description, category) in built_in_names {
        let route_plugin = existing_plugins.iter().find(|p| p.name == name);
        let enabled = route_plugin.is_some();
        let priority = route_plugin.map(|p| p.order).unwrap_or(0);
        let config_yaml = route_plugin
            .and_then(|p| p.args.as_ref())
            .and_then(|args| serde_yaml::to_string(args).ok())
            .unwrap_or_default();

        response_plugins.push(serde_json::json!({
            "name": name,
            "title": title,
            "description": description,
            "category": category,
            "builtIn": true,
            "enabled": enabled,
            "priority": priority,
            "configYaml": config_yaml
        }));
    }

    (StatusCode::OK, Json(ApiResponse::success(response_plugins))).into_response()
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）
pub async fn update_route_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    Json(payload): Json<RoutePluginPayload>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let route = match config.routes.iter_mut().find(|r| r.id == route_id) {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiResponse {
                    code: 404,
                    data: (),
                    message: format!("未找到路由: {}", route_id),
                }),
            )
                .into_response();
        }
    };

    // 先移除同名插件（无论启用还是禁用都重置）
    route.plugins.retain(|p| p.name != plugin_name);

    // 仅在启用时重新插入
    if payload.enabled {
        let args: Option<serde_json::Value> = if payload.config_yaml.trim().is_empty() {
            None
        } else {
            serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml).ok()
        };

        route.plugins.push(galax_router::PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority,
        });
    }

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!(
                "成功更新路由 [{}] 的插件 [{}] 配置，已保存到配置源",
                route_id,
                plugin_name
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存动态配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存动态配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

// 获取服务列表
pub async fn get_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let mut services_response = Vec::new();
    let dynamic_config = state.config_source.load_config().await.ok();

    if let Ok(content) = std::fs::read_to_string(&state.static_config_path) {
        if let Ok(gateway_config) = serde_yaml::from_str::<serde_yaml::Value>(&content) {
            if let Some(discovery_list) = gateway_config
                .get("discovery")
                .and_then(|d| d.as_sequence())
            {
                for disc in discovery_list {
                    if disc.get("type").and_then(|t| t.as_str()) == Some("Static") {
                        if let Some(services_map) =
                            disc.get("services").and_then(|s| s.as_mapping())
                        {
                            for (svc_name_val, instances_val) in services_map {
                                let svc_name =
                                    svc_name_val.as_str().unwrap_or_default().to_string();
                                if svc_name.is_empty() {
                                    continue;
                                }

                                let mut endpoints = Vec::new();
                                let mut instances = Vec::new();

                                if let Some(inst_list) = instances_val.as_sequence() {
                                    for inst in inst_list {
                                        let ip = inst
                                            .get("ip")
                                            .and_then(|i| i.as_str())
                                            .unwrap_or_default()
                                            .to_string();
                                        let port =
                                            inst.get("port").and_then(|p| p.as_u64()).unwrap_or(80)
                                                as u16;
                                        let weight = inst
                                            .get("weight")
                                            .and_then(|w| w.as_u64())
                                            .unwrap_or(100)
                                            as u32;

                                        endpoints.push(format!("{}:{}", ip, port));
                                        instances.push(serde_json::json!({
                                            "ip": ip,
                                            "port": port,
                                            "weight": weight,
                                            "healthy": true,
                                            "protocol": "HTTP"
                                        }));
                                    }
                                }

                                let (lb_policy, scheme) = if let Some(ref config) = dynamic_config {
                                    if let Some(svc_conf) = config.services.get(&svc_name) {
                                        let s_str = match svc_conf.scheme {
                                            galax_config::Scheme::Https => "https",
                                            galax_config::Scheme::Http => "http",
                                        };
                                        (svc_conf.lb_policy.clone(), s_str.to_string())
                                    } else {
                                        ("round_robin".to_string(), "http".to_string())
                                    }
                                } else {
                                    ("round_robin".to_string(), "http".to_string())
                                };

                                services_response.push(serde_json::json!({
                                    "name": svc_name,
                                    "port": instances.first().and_then(|i| i.get("port").and_then(|p| p.as_u64())).unwrap_or(80),
                                    "namespace": "default",
                                    "type": "Static",
                                    "endpoints": endpoints,
                                    "instances": instances,
                                    "lbPolicy": lb_policy,
                                    "scheme": scheme
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    if services_response.is_empty() {
        let get_svc_conf = |name: &str| {
            if let Some(ref config) = dynamic_config {
                if let Some(svc_conf) = config.services.get(name) {
                    let s_str = match svc_conf.scheme {
                        galax_config::Scheme::Https => "https",
                        galax_config::Scheme::Http => "http",
                    };
                    return (svc_conf.lb_policy.clone(), s_str.to_string());
                }
            }
            ("round_robin".to_string(), "http".to_string())
        };

        let (p1, s1) = get_svc_conf("galax-portal-service");
        let (p2, s2) = get_svc_conf("galax-auth-service");
        let (p3, s3) = get_svc_conf("ai-core-service");

        services_response = vec![
            serde_json::json!({
                "name": "galax-portal-service",
                "port": 80,
                "namespace": "default",
                "type": "Static",
                "endpoints": ["127.0.0.1:80"],
                "instances": [
                    { "ip": "127.0.0.1", "port": 80, "weight": 100, "healthy": true, "protocol": "HTTP" }
                ],
                "lbPolicy": p1,
                "scheme": s1
            }),
            serde_json::json!({
                "name": "galax-auth-service",
                "port": 8080,
                "namespace": "security",
                "type": "Static",
                "endpoints": ["127.0.0.1:8080"],
                "instances": [
                    { "ip": "127.0.0.1", "port": 8080, "weight": 100, "healthy": true, "protocol": "HTTP" }
                ],
                "lbPolicy": p2,
                "scheme": s2
            }),
            serde_json::json!({
                "name": "ai-core-service",
                "port": 443,
                "namespace": "ai-system",
                "type": "Static",
                "endpoints": ["127.0.0.1:443"],
                "instances": [
                    { "ip": "127.0.0.1", "port": 443, "weight": 100, "healthy": true, "protocol": "HTTPS" }
                ],
                "lbPolicy": p3,
                "scheme": s3
            }),
        ];
    }

    Json(ApiResponse::success(services_response))
}

pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfigPayload>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let scheme_enum = match payload.scheme.as_deref() {
        Some("https") => galax_config::Scheme::Https,
        _ => galax_config::Scheme::Http,
    };

    config.services.insert(
        service_name.clone(),
        galax_config::ServiceConfig {
            lb_policy: payload.lb_policy.clone(),
            scheme: scheme_enum,
        },
    );

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!(
                "成功更新服务 [{}] 的负载均衡配置，已存入配置源",
                service_name
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存服务 [{}] 的配置失败: {:?}", service_name, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存配置源失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

pub async fn get_global_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let dynamic_config = state.config_source.load_config().await.ok();

    // 内置的可用插件模板
    let built_in_templates = vec![
        serde_json::json!({
          "name": "AddRequestHeader",
          "title": "添加请求头 (AddRequestHeader)",
          "description": "在请求向下游转发前，向请求中添加指定的 HTTP 请求头。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "AddResponseHeader",
          "title": "添加响应头 (AddResponseHeader)",
          "description": "向客户端返回的响应中添加指定的 HTTP 响应头。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "SetRequestHeader",
          "title": "设置请求头 (SetRequestHeader)",
          "description": "设置请求中指定的 HTTP 请求头，若存在则直接覆盖旧值。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "SetResponseHeader",
          "title": "设置响应头 (SetResponseHeader)",
          "description": "设置返回响应中指定的 HTTP 响应头，若存在则直接覆盖旧值。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "RemoveRequestHeader",
          "title": "删除请求头 (RemoveRequestHeader)",
          "description": "转发请求到下游前，在请求中删除指定的 HTTP 请求头。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "RemoveResponseHeader",
          "title": "删除响应头 (RemoveResponseHeader)",
          "description": "向客户端返回响应前，在响应体中删除指定的 HTTP 响应头。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "ApiSignature",
          "title": "API 签名校验 (ApiSignature)",
          "description": "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
          "category": "auth",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "CircuitBreaker",
          "title": "熔断降级 (CircuitBreaker)",
          "description": "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
          "category": "security",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "Cors",
          "title": "跨域配置 (Cors)",
          "description": "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
          "category": "security",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "GrayRelease",
          "title": "灰度发布 (GrayRelease)",
          "description": "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "IPRestriction",
          "title": "IP 访问控制 (IPRestriction)",
          "description": "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
          "category": "security",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "RateLimit",
          "title": "限流保护 (RateLimit)",
          "description": "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "Redirect",
          "title": "协议重定向 (Redirect)",
          "description": "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
          "category": "traffic",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "RequestId",
          "title": "链路唯一标识 (RequestId)",
          "description": "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
          "category": "security",
          "builtIn": true
        }),
        serde_json::json!({
          "name": "RequestSizeLimit",
          "title": "请求大小限制 (RequestSizeLimit)",
          "description": "限制客户端允许上传的单次最大请求体字节大小，阻断大文件滥用。",
          "category": "security",
          "builtIn": true
        }),
    ];

    let mut response_plugins = Vec::new();

    // 1. 处理所有内置插件模板
    for mut p in built_in_templates {
        let name = p
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or_default()
            .to_string();
        let mut enabled = false;
        let mut priority = -100;
        let mut config_yaml = "".to_string();

        if let Some(ref config) = dynamic_config {
            if let Some(global_p) = config.global_plugins.iter().find(|gp| gp.name == name) {
                enabled = true;
                priority = global_p.order;
                if let Some(ref args) = global_p.args {
                    if let Ok(y_str) = serde_yaml::to_string(args) {
                        config_yaml = y_str;
                    }
                }
            }
        }

        if let Some(obj) = p.as_object_mut() {
            obj.insert("enabled".to_string(), serde_json::Value::Bool(enabled));
            obj.insert(
                "priority".to_string(),
                serde_json::Value::Number(priority.into()),
            );
            obj.insert(
                "configYaml".to_string(),
                serde_json::Value::String(config_yaml),
            );
        }
        response_plugins.push(p);
    }

    // 2. 动态搜集并追加那些「在配置文件中配置了，但不在上述内置列表中」的自定义插件
    if let Some(ref config) = dynamic_config {
        for global_p in &config.global_plugins {
            let name_exists = response_plugins
                .iter()
                .any(|p| p.get("name").and_then(|n| n.as_str()) == Some(&global_p.name));

            if !name_exists {
                let mut config_yaml = "".to_string();
                if let Some(ref args) = global_p.args {
                    if let Ok(y_str) = serde_yaml::to_string(args) {
                        config_yaml = y_str;
                    }
                }

                let custom_plugin = serde_json::json!({
                    "name": global_p.name,
                    "title": format!("{} (自定义)", global_p.name),
                    "description": format!("从动态配置文件中加载的自定义插件，优先级 order 为 {}。", global_p.order),
                    "category": "auth",
                    "builtIn": false,
                    "enabled": true,
                    "priority": global_p.order,
                    "configYaml": config_yaml
                });
                response_plugins.push(custom_plugin);
            }
        }
    }

    Json(ApiResponse::success(response_plugins))
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    config.global_plugins.retain(|p| p.name != plugin_name);

    if payload.enabled {
        let args = if payload.config_yaml.trim().is_empty() {
            None
        } else {
            match serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml) {
                Ok(v) => Some(v),
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(ApiResponse {
                            code: 400,
                            data: (),
                            message: format!("YAML 格式解析失败: {}", e),
                        }),
                    )
                        .into_response();
                }
            }
        };

        config.global_plugins.push(galax_router::PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        });
    }

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!(
                "成功更新全局插件 [{}] 状态，enabled={}",
                plugin_name,
                payload.enabled
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存全局插件 [{}] 配置失败: {:?}", plugin_name, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存配置源失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

pub async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let list: Vec<serde_json::Value> = config
        .domains
        .iter()
        .map(|d| {
            serde_json::json!({
                "name": d.host,
                "enableHttps": d.enable_https,
                "certIdentifier": d.certificate_id,
                "createTime": "2026-07-08 12:00:00"
            })
        })
        .collect();

    Json(ApiResponse::success(list)).into_response()
}

pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainPayload>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let enable_https = if payload.protocol == "https" {
        if payload.mustHttps {
            "force".to_string()
        } else {
            "on".to_string()
        }
    } else {
        "off".to_string()
    };

    // 检查绑定的证书是否存在
    if let Some(cert_id) = &payload.certIdentifier {
        if !cert_id.is_empty() && !config.certificates.iter().any(|c| &c.id == cert_id) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse {
                    code: 400,
                    data: (),
                    message: format!("关联证书 [{}] 不存在", cert_id),
                }),
            )
                .into_response();
        }
    }

    // 存在就更新，不存在就插入
    if let Some(d) = config.domains.iter_mut().find(|d| d.host == payload.name) {
        d.certificate_id = payload.certIdentifier.filter(|s| !s.is_empty());
        d.enable_https = enable_https;
    } else {
        config.domains.push(galax_config::DomainConfig {
            host: payload.name.clone(),
            certificate_id: payload.certIdentifier.filter(|s| !s.is_empty()),
            enable_https,
        });
    }

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功保存域名配置 [{}] 到配置源", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存域名配置失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    config.domains.retain(|d| d.host != name);

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功从配置源删除域名 [{}]", name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("删除域名失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("删除配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

pub async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    let list: Vec<serde_json::Value> = config
        .certificates
        .iter()
        .map(|c| {
            // 计算绑定当前证书的域名列表
            let domains: Vec<String> = config
                .domains
                .iter()
                .filter(|d| d.certificate_id.as_ref() == Some(&c.id))
                .map(|d| d.host.clone())
                .collect();

            // 解析证书有效期
            let mut validity_start = "".to_string();
            let mut validity_end = "".to_string();
            if let Ok(x509) = openssl::x509::X509::from_pem(c.cert.as_bytes()) {
                validity_start = x509.not_before().to_string();
                validity_end = x509.not_after().to_string();
            }
            if validity_start.is_empty() {
                validity_start = "2026-07-08 00:00:00".to_string();
                validity_end = "2027-07-08 23:59:59".to_string();
            }

            serde_json::json!({
                "name": c.id,
                "cert": c.cert,
                "key": c.key,
                "domains": domains,
                "validityStart": validity_start,
                "validityEnd": validity_end
            })
        })
        .collect();

    Json(ApiResponse::success(list)).into_response()
}

pub async fn create_tls_certificate(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CertificatePayload>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    // 存在就更新，不存在就插入
    if let Some(c) = config
        .certificates
        .iter_mut()
        .find(|c| c.id == payload.name)
    {
        c.cert = payload.cert.clone();
        c.key = payload.key.clone();
    } else {
        config.certificates.push(galax_config::CertificateConfig {
            id: payload.name.clone(),
            cert: payload.cert.clone(),
            key: payload.key.clone(),
        });
    }

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功保存证书 [{}] 到配置源", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("保存证书失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("保存配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let mut config = match state.config_source.load_config().await {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("读取动态配置失败: {}", e),
                }),
            )
                .into_response();
        }
    };

    // 强引用完整性：若还有域名绑定到该证书，拒绝删除以避免网关崩溃
    if config
        .domains
        .iter()
        .any(|d| d.certificate_id.as_ref() == Some(&id))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse {
                code: 400,
                data: (),
                message: "无法删除此证书：当前仍有域名与其绑定，请先修改域名的证书关联".to_string(),
            }),
        )
            .into_response();
    }

    config.certificates.retain(|c| c.id != id);

    match state.config_source.save_config(&config).await {
        Ok(_) => {
            log::info!("成功从配置源删除证书 [{}]", id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => {
            log::error!("删除证书失败: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse {
                    code: 500,
                    data: (),
                    message: format!("删除配置失败: {}", e),
                }),
            )
                .into_response()
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMetrics {
    pub active_requests: i64,
    pub ws_active_connections: i64,
    pub routes_count: i64,
    pub config_rebuild_failures: u64,
    pub route_match_failures: u64,
    pub requests_total: Vec<RequestMetric>,
    pub upstream_errors: Vec<UpstreamErrorMetric>,
    pub plugin_short_circuits: Vec<PluginShortCircuitMetric>,
    pub request_duration: Vec<RequestDurationMetric>,
    pub cpu_seconds_total: f64,
    pub memory_resident_bytes: u64,
    pub memory_virtual_bytes: u64,
    pub open_fds: u64,
    pub max_fds: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMetric {
    pub route: String,
    pub method: String,
    pub status: String,
    pub value: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamErrorMetric {
    pub route: String,
    pub error_type: String,
    pub value: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginShortCircuitMetric {
    pub route: String,
    pub plugin: String,
    pub status: String,
    pub value: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDurationMetric {
    pub route: String,
    pub method: String,
    pub count: u64,
    pub sum: f64,
    pub avg_duration_ms: f64,
}

pub async fn metrics_handler() -> impl IntoResponse {
    let metric_families = prometheus::gather();
    
    let mut active_requests = 0;
    let mut ws_active_connections = 0;
    let mut routes_count = 0;
    let mut config_rebuild_failures = 0;
    let mut route_match_failures = 0;
    let mut requests_total = Vec::new();
    let mut upstream_errors = Vec::new();
    let mut plugin_short_circuits = Vec::new();
    let mut request_duration = Vec::new();
    let mut cpu_seconds_total = 0.0;
    let mut memory_resident_bytes = 0;
    let mut memory_virtual_bytes = 0;
    let mut open_fds = 0;
    let mut max_fds = 0;
    
    for mf in metric_families {
        let name = mf.get_name();
        for m in mf.get_metric() {
            let mut label_map = std::collections::HashMap::new();
            for lp in m.get_label() {
                label_map.insert(lp.get_name(), lp.get_value());
            }
            
            match name {
                "galax_active_requests" => {
                    active_requests = m.get_gauge().get_value() as i64;
                }
                "galax_ws_active_connections" => {
                    ws_active_connections = m.get_gauge().get_value() as i64;
                }
                "galax_routes_count" => {
                    routes_count = m.get_gauge().get_value() as i64;
                }
                "galax_config_rebuild_failures" => {
                    config_rebuild_failures = m.get_counter().get_value() as u64;
                }
                "galax_route_match_failures_total" => {
                    route_match_failures = m.get_counter().get_value() as u64;
                }
                "process_cpu_seconds_total" => {
                    cpu_seconds_total = m.get_counter().get_value();
                }
                "process_resident_memory_bytes" => {
                    memory_resident_bytes = m.get_gauge().get_value() as u64;
                }
                "process_virtual_memory_bytes" => {
                    memory_virtual_bytes = m.get_gauge().get_value() as u64;
                }
                "process_open_fds" => {
                    open_fds = m.get_gauge().get_value() as u64;
                }
                "process_max_fds" => {
                    max_fds = m.get_gauge().get_value() as u64;
                }
                "galax_requests_total" => {
                    let route = label_map.get("route").cloned().unwrap_or_default().to_string();
                    let method = label_map.get("method").cloned().unwrap_or_default().to_string();
                    let status = label_map.get("status").cloned().unwrap_or_default().to_string();
                    let value = m.get_counter().get_value() as u64;
                    requests_total.push(RequestMetric {
                        route,
                        method,
                        status,
                        value,
                    });
                }
                "galax_upstream_errors_total" => {
                    let route = label_map.get("route").cloned().unwrap_or_default().to_string();
                    let error_type = label_map.get("error_type").cloned().unwrap_or_default().to_string();
                    let value = m.get_counter().get_value() as u64;
                    upstream_errors.push(UpstreamErrorMetric {
                        route,
                        error_type,
                        value,
                    });
                }
                "galax_plugin_short_circuits_total" => {
                    let route = label_map.get("route").cloned().unwrap_or_default().to_string();
                    let plugin = label_map.get("plugin").cloned().unwrap_or_default().to_string();
                    let status = label_map.get("status").cloned().unwrap_or_default().to_string();
                    let value = m.get_counter().get_value() as u64;
                    plugin_short_circuits.push(PluginShortCircuitMetric {
                        route,
                        plugin,
                        status,
                        value,
                    });
                }
                "galax_request_duration_seconds" => {
                    let route = label_map.get("route").cloned().unwrap_or_default().to_string();
                    let method = label_map.get("method").cloned().unwrap_or_default().to_string();
                    let hist = m.get_histogram();
                    let count = hist.get_sample_count();
                    let sum = hist.get_sample_sum();
                    let avg_duration_ms = if count > 0 {
                        (sum / count as f64) * 1000.0
                    } else {
                        0.0
                    };
                    request_duration.push(RequestDurationMetric {
                        route,
                        method,
                        count,
                        sum,
                        avg_duration_ms,
                    });
                }
                _ => {}
            }
        }
    }
    
    let metrics = SystemMetrics {
        active_requests,
        ws_active_connections,
        routes_count,
        config_rebuild_failures,
        route_match_failures,
        requests_total,
        upstream_errors,
        plugin_short_circuits,
        request_duration,
        cpu_seconds_total,
        memory_resident_bytes,
        memory_virtual_bytes,
        open_fds,
        max_fds,
    };
    
    Json(ApiResponse::success(metrics))
}
