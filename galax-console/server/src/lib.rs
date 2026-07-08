use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, put},
};
use galax_config::ConfigSource;
use galax_core::Gateway;
use galax_router::predicates::{HeaderMatch, RegexSpec};
use galax_router::{Predicates, RouteDefinition, UpstreamTarget};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::cors::CorsLayer;

#[cfg(not(feature = "embed"))]
use tower_http::services::{ServeDir, ServeFile};

// 如果启用了编译期嵌入特性，声明嵌入前端资源的结构体
#[cfg(feature = "embed")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../frontend/dist"]
struct FrontendAssets;

// 系统共享状态，保护配置读写并指向统一的配置源
struct AppState {
    config_source: Arc<dyn ConfigSource>,
    static_config_path: PathBuf,
}

// 统一 API 响应包装
#[derive(Serialize)]
struct ApiResponse<T> {
    code: u16,
    data: T,
    message: String,
}

impl<T> ApiResponse<T> {
    fn success(data: T) -> Self {
        Self {
            code: 200,
            data,
            message: "success".to_string(),
        }
    }
}

// ==================== 1. 定义与前端匹配的路由数据结构 ====================
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrontendHeader {
    key: String,
    match_type: String, // EQUAL, PRE, REGULAR
    match_value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrontendRoute {
    name: String,                 // 对应 RouteDefinition.id
    domains: Vec<String>,         // 对应 predicates.header["Host"]
    paths: Vec<String>,           // 对应 predicates.path
    status: String,               // 固定 "已生效"
    methods: Vec<String>,         // 对应 predicates.method
    headers: Vec<FrontendHeader>, // 对应 predicates.header (排除 Host)
    strip_prefix: Option<usize>,  // 对应 strip_prefix
    strip_index: Option<usize>,   // 对应 strip_index
    timeout: Option<u64>,         // 对应 timeout
    upstream_type: String,        // "lb" 或 "direct"
    service_name: Option<String>, // lb 模式下的服务名
    direct_host: Option<String>,  // direct 模式下的直连主机地址
    is_websocket: bool,           // 是否升级 WebSocket
}

// ==================== 2. 核心转换函数 ====================

// 将网关路由定义转换为前端路由
fn route_def_to_frontend(def: &RouteDefinition) -> FrontendRoute {
    let mut domains = Vec::new();
    let mut headers = Vec::new();
    let mut methods = Vec::new();
    let mut paths = Vec::new();

    let pred = &def.predicates;

    // Path
    if let Some(ref p_list) = pred.path {
        paths = p_list.clone();
    }

    // Method
    if let Some(ref m_list) = pred.method {
        methods = m_list.clone();
    }

    // Header & Host
    if let Some(ref h_map) = pred.header {
        for (k, matcher) in h_map {
            if k.eq_ignore_ascii_case("Host") {
                match matcher {
                    HeaderMatch::Exact(v) => {
                        domains.push(v.clone());
                    }
                    HeaderMatch::Prefix(v) => {
                        domains.push(v.clone());
                    }
                    HeaderMatch::Regex(re) => {
                        let pattern_str = serde_json::to_string(re).unwrap_or_default();
                        let clean_pattern = pattern_str.trim_matches('"');
                        let inner = clean_pattern
                            .strip_prefix('^')
                            .unwrap_or(clean_pattern)
                            .strip_suffix('$')
                            .unwrap_or(clean_pattern);
                        for d in inner.split('|') {
                            domains.push(d.to_string());
                        }
                    }
                }
            } else {
                let (match_type, match_value) = match matcher {
                    HeaderMatch::Exact(v) => ("EQUAL".to_string(), v.clone()),
                    HeaderMatch::Prefix(v) => ("PRE".to_string(), v.clone()),
                    HeaderMatch::Regex(re) => {
                        let pattern_str = serde_json::to_string(re).unwrap_or_default();
                        let clean_pattern = pattern_str.trim_matches('"').to_string();
                        ("REGULAR".to_string(), clean_pattern)
                    }
                };
                headers.push(FrontendHeader {
                    key: k.clone(),
                    match_type,
                    match_value,
                });
            }
        }
    }

    // 2. 处理 Upstream target 并转换类型
    let target = UpstreamTarget::parse(&def.uri);
    let (upstream_type, service_name, direct_host, is_websocket) = match target {
        UpstreamTarget::LoadBalance { service_name, .. } => {
            ("lb".to_string(), Some(service_name), None, false)
        }
        UpstreamTarget::LoadBalanceWs { service_name, .. } => {
            ("lb".to_string(), Some(service_name), None, true)
        }
        UpstreamTarget::Direct { host, .. } => ("direct".to_string(), None, Some(host), false),
        UpstreamTarget::DirectWs { host, .. } => ("direct".to_string(), None, Some(host), true),
    };

    FrontendRoute {
        name: def.id.clone(),
        domains,
        paths,
        status: "已生效".to_string(),
        methods,
        headers,
        strip_prefix: def.strip_prefix,
        strip_index: def.strip_index,
        timeout: def.timeout,
        upstream_type,
        service_name,
        direct_host,
        is_websocket,
    }
}

// 将前端提交的数据转换为网关的路由定义
fn frontend_to_route_def(r: &FrontendRoute) -> Result<RouteDefinition, String> {
    if r.name.is_empty() {
        return Err("路由名称不能为空".to_string());
    }

    let uri = match r.upstream_type.as_str() {
        "lb" => {
            let svc_name = r.service_name.as_deref().unwrap_or("");
            if svc_name.is_empty() {
                return Err("负载均衡模式下，目标微服务名称不能为空".to_string());
            }
            if r.is_websocket {
                format!("lb:ws://{}", svc_name)
            } else {
                format!("lb://{}", svc_name)
            }
        }
        "direct" => {
            let host = r.direct_host.as_deref().unwrap_or("");
            if host.is_empty() {
                return Err("静态直连模式下，目标直连地址不能为空".to_string());
            }
            if r.is_websocket {
                if host.starts_with("ws://") || host.starts_with("wss://") {
                    host.to_string()
                } else {
                    format!("ws://{}", host)
                }
            } else {
                if host.starts_with("http://") || host.starts_with("https://") {
                    host.to_string()
                } else {
                    format!("http://{}", host)
                }
            }
        }
        _ => {
            return Err(format!("不支持的目标服务类型: {}", r.upstream_type));
        }
    };

    let path = if r.paths.is_empty() {
        None
    } else {
        Some(r.paths.clone())
    };

    let method = if r.methods.is_empty() {
        None
    } else {
        Some(r.methods.clone())
    };

    let mut header_map = HashMap::new();

    for h in &r.headers {
        let matcher = match h.match_type.as_str() {
            "EQUAL" => HeaderMatch::Exact(h.match_value.clone()),
            "PRE" => HeaderMatch::Prefix(h.match_value.clone()),
            "REGULAR" => {
                let spec = RegexSpec::new(&h.match_value)
                    .map_err(|e| format!("请求头正则编译失败: {}", e))?;
                HeaderMatch::Regex(spec)
            }
            _ => HeaderMatch::Exact(h.match_value.clone()),
        };
        header_map.insert(h.key.clone(), matcher);
    }

    if !r.domains.is_empty() {
        let host_matcher = if r.domains.len() == 1 {
            HeaderMatch::Exact(r.domains[0].clone())
        } else {
            let re_str = format!("^({})$", r.domains.join("|"));
            let spec = RegexSpec::new(&re_str).map_err(|e| format!("域名正则编译失败: {}", e))?;
            HeaderMatch::Regex(spec)
        };
        header_map.insert("Host".to_string(), host_matcher);
    }

    let header = if header_map.is_empty() {
        None
    } else {
        Some(header_map)
    };

    Ok(RouteDefinition {
        id: r.name.clone(),
        uri,
        predicates: Predicates {
            path,
            method,
            header,
            ..Default::default()
        },
        plugins: Vec::new(),
        strip_prefix: r.strip_prefix,
        strip_index: r.strip_index,
        timeout: r.timeout,
    })
}

// ==================== 3. API 路由处理器 ====================

async fn login_handler() -> impl IntoResponse {
    let user_info = serde_json::json!({
        "username": "admin",
        "displayName": "系统管理员",
        "type": "admin",
        "avatarUrl": "https://api.dicebear.com/7.x/bottts/svg?seed=Galax"
    });
    Json(ApiResponse::success(user_info))
}

async fn user_info_handler() -> impl IntoResponse {
    let user_info = serde_json::json!({
        "username": "admin",
        "displayName": "系统管理员",
        "type": "admin",
        "avatarUrl": "https://api.dicebear.com/7.x/bottts/svg?seed=Galax"
    });
    Json(ApiResponse::success(user_info))
}

async fn system_config_handler() -> impl IntoResponse {
    let sys_config = serde_json::json!({
        "console.version": "1.0.0-real",
        "login.mock": "false"
    });
    Json(ApiResponse::success(sys_config))
}

// 获取路由列表
async fn get_routes(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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
async fn create_route(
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
async fn update_route(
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
        route_def.timeout = existing_route.timeout;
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
async fn delete_route(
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
async fn get_route_plugins(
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

/// 路由级插件更新请求体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoutePluginPayload {
    enabled: bool,
    config_yaml: String,
    priority: i32,
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）
async fn update_route_plugin(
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
async fn get_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceConfigPayload {
    lb_policy: String,
    scheme: Option<String>,
}

async fn update_service_config(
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

async fn get_wasm_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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
        let mut priority = 100;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginConfigPayload {
    enabled: bool,
    config_yaml: String,
    priority: Option<i32>,
}

async fn update_wasm_plugin(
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

#[derive(Debug, Deserialize, Serialize)]
#[allow(non_snake_case)]
pub struct DomainPayload {
    pub name: String,
    pub protocol: String, // http 或 https
    pub certIdentifier: Option<String>,
    pub mustHttps: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CertificatePayload {
    pub name: String,
    pub cert: String,
    pub key: String,
}

async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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

async fn create_domain(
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

async fn delete_domain(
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

async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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

async fn create_tls_certificate(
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

async fn delete_tls_certificate(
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

// ==================== 4. 前端网页静态托管设置 (条件编译) ====================

// 编译期嵌入网页的 fallback 处理器
#[cfg(feature = "embed")]
async fn fallback_embed_handler(req: axum::http::Request<axum::body::Body>) -> impl IntoResponse {
    let path = req.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match FrontendAssets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [(axum::http::header::CONTENT_TYPE, mime.as_ref())],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => match FrontendAssets::get("index.html") {
            Some(index_content) => (
                [(axum::http::header::CONTENT_TYPE, "text/html")],
                index_content.data.into_owned(),
            )
                .into_response(),
            None => (StatusCode::NOT_FOUND, "404 - index.html 丢失").into_response(),
        },
    }
}

// 配置静态托管路由器
#[cfg(feature = "embed")]
fn setup_frontend_routing(app: Router) -> Router {
    log::info!("已启动编译期嵌入（rust-embed）托管前端网页");
    app.fallback(fallback_embed_handler)
}

#[cfg(not(feature = "embed"))]
fn setup_frontend_routing(app: Router) -> Router {
    let frontend_dist_path = if Path::new("./dist").exists() {
        PathBuf::from("./dist")
    } else if Path::new("./galax-console/frontend/dist").exists() {
        PathBuf::from("./galax-console/frontend/dist")
    } else {
        PathBuf::from("../frontend/dist")
    };

    if frontend_dist_path.exists() {
        log::info!(
            "【条件编译特性】已检测到前端 dist 目录，启用运行期磁盘托管: {:?}",
            frontend_dist_path
        );
        let static_service = ServeDir::new(&frontend_dist_path)
            .fallback(ServeFile::new(frontend_dist_path.join("index.html")));
        app.fallback_service(static_service)
    } else {
        log::warn!("【条件编译特性】未启用嵌入且前端 dist 目录不存在。当前控制台仅以 API 模式运行");
        app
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
        .route("/plugins", get(get_wasm_plugins))
        .route("/plugins/:name", put(update_wasm_plugin))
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
