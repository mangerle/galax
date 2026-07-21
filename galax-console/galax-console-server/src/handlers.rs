use axum::{
    Extension, Json,
    extract::{Path as AxumPath, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use crate::models::{
    CertificatePayload, DomainPayload, FrontendRoute, LoginRequest, LoginResponse,
    PluginConfigPayload, PluginShortCircuitMetric, RequestDurationMetric, RequestMetric,
    RoutePluginPayload, ServiceConfigPayload, SystemMetrics, UpstreamErrorMetric, UserInfo,
    frontend_to_route_def, protocol_to_scheme, route_def_to_frontend,
};
use crate::service::{ApiResponse, AppState, Session};
use galax_discovery::DiscoveryClient;

// ==================== 宏与辅助工具 ====================

macro_rules! load_config_or_err {
    ($state:expr) => {
        match $state.config_store.load_config().await {
            Ok(cfg) => cfg,
            Err(e) => {
                log::error!("读取动态配置失败: {:?}", e);
                return internal_server_error(format!("读取动态配置失败: {}", e));
            }
        }
    };
}

/// 业务冲突标记错误(重复创建、引用约束等)。
/// 在 modify_all 闭包内以 `anyhow::bail!(ConflictErr(..))` 抛出,
/// 由 [`map_store_err`] 精确 downcast 后映射为 400。
#[derive(Debug)]
struct ConflictErr(String);

impl std::fmt::Display for ConflictErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConflictErr {}

/// 目标不存在标记错误,由 [`map_store_err`] 映射为 404。
#[derive(Debug)]
struct NotFoundErr(String);

impl std::fmt::Display for NotFoundErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFoundErr {}

/// 统一映射配置仓库写入错误:业务冲突 -> 400,目标不存在 -> 404,
/// 其余(语义校验失败 / IO 失败等) -> 500。
fn map_store_err(e: anyhow::Error) -> Response {
    if let Some(c) = e.downcast_ref::<ConflictErr>() {
        return bad_request(c.0.clone());
    }
    if let Some(n) = e.downcast_ref::<NotFoundErr>() {
        return not_found(n.0.clone());
    }
    log::error!("写入动态配置失败: {:?}", e);
    internal_server_error(format!("保存动态配置失败: {}", e))
}

struct BuiltInPluginMeta {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    category: &'static str,
}

const BUILT_IN_PLUGINS: &[BuiltInPluginMeta] = &[
    BuiltInPluginMeta {
        name: "Header",
        title: "Header 头修饰 (Header)",
        description: "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "ApiSignature",
        title: "API 签名校验 (ApiSignature)",
        description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "CircuitBreaker",
        title: "熔断降级 (CircuitBreaker)",
        description: "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Cors",
        title: "跨域配置 (Cors)",
        description: "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "GrayRelease",
        title: "灰度发布 (GrayRelease)",
        description: "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "IPRestriction",
        title: "IP 访问控制 (IPRestriction)",
        description: "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "RateLimit",
        title: "限流保护 (RateLimit)",
        description: "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Redirect",
        title: "协议重定向 (Redirect)",
        description: "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestId",
        title: "链路唯一标识 (RequestId)",
        description: "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "RequestSizeLimit",
        title: "请求大小限制 (RequestSizeLimit)",
        description: "限制客户端允许上传的单次最大请求体字节大小，阻断大文件滥用。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Mock",
        title: "Mock 固定响应 (Mock)",
        description: "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Jwt",
        title: "JWT 鉴权 (Jwt)",
        description: "校验 JWT 签名与 exp/nbf/iss/aud 声明，支持 HMAC/RSA/ECDSA/EdDSA 全算法，并可将指定 claims 注入下游请求头。",
        category: "auth",
    },
];

// ==================== 认证中间件与会话处理器 ====================

/// 当前登录用户,由认证中间件解析后注入到请求扩展中供下游 handler 使用。
#[derive(Clone)]
pub struct CurrentUser {
    pub username: String,
    pub token: String,
}

/// 会话有效期:勾选"自动登录"为 7 天,否则为 1 小时。
fn session_ttl(remember: bool) -> Duration {
    if remember {
        Duration::from_secs(7 * 24 * 60 * 60)
    } else {
        Duration::from_secs(60 * 60)
    }
}

// ==================== 统一的错误响应生成器 ====================

fn error_response(status: StatusCode, code: u16, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiResponse {
            code,
            data: (),
            message: message.into(),
        }),
    )
        .into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    error_response(StatusCode::BAD_REQUEST, 400, message)
}

fn unauthorized(message: impl Into<String>) -> Response {
    error_response(StatusCode::UNAUTHORIZED, 401, message)
}

fn not_found(message: impl Into<String>) -> Response {
    error_response(StatusCode::NOT_FOUND, 404, message)
}

fn internal_server_error(message: impl Into<String>) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, 500, message)
}

/// 认证中间件:校验 Authorization: Bearer <token>,通过后注入 [`CurrentUser`]。
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    let token = match token {
        Some(t) => t,
        None => return unauthorized("未登录或缺少认证信息"),
    };

    // 读锁校验会话有效性,避免长期持锁。
    let current = {
        let sessions = state.sessions.read().await;
        match sessions.get(&token) {
            Some(session) if !session.is_expired() => Some(CurrentUser {
                username: session.username.clone(),
                token: token.clone(),
            }),
            _ => None,
        }
    };

    match current {
        Some(current) => {
            let mut request = request;
            request.extensions_mut().insert(current);
            next.run(request).await
        }
        None => {
            // 过期或无效,清理可能存在的过期 token 后拒绝。
            state.sessions.write().await.remove(&token);
            unauthorized("登录已过期或凭证无效,请重新登录")
        }
    }
}

// ==================== API 路由处理器 ====================

/// 登录:校验账号密码,签发会话 token。
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<LoginRequest>,
) -> Response {
    let account = state
        .accounts
        .iter()
        .find(|a| a.username == payload.username && a.password == payload.password);

    match account {
        Some(acc) => {
            let token = Uuid::new_v4().to_string();
            let expires_at = SystemTime::now() + session_ttl(payload.remember);
            state.sessions.write().await.insert(
                token.clone(),
                Session {
                    username: acc.username.clone(),
                    expires_at,
                },
            );
            let user = UserInfo::from_username(&acc.username);
            (
                StatusCode::OK,
                Json(ApiResponse::success(LoginResponse { token, user })),
            )
                .into_response()
        }
        None => bad_request("用户名或密码错误"),
    }
}

/// 登出:注销当前会话 token。
pub async fn logout_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> impl IntoResponse {
    state.sessions.write().await.remove(&current.token);
    Json(ApiResponse::success(()))
}

/// 获取当前登录用户信息。
pub async fn user_info_handler(Extension(current): Extension<CurrentUser>) -> impl IntoResponse {
    Json(ApiResponse::success(UserInfo::from_username(
        &current.username,
    )))
}

// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ApiResponse::success((*state.system_info).clone()))
}

// 获取路由列表
pub async fn get_routes(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    let frontend_routes: Vec<FrontendRoute> =
        config.routes.iter().map(route_def_to_frontend).collect();

    (StatusCode::OK, Json(ApiResponse::success(frontend_routes))).into_response()
}

// 新建路由(严格 create 语义:拒绝重复)
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    let route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return bad_request(err_msg);
        }
    };

    // 「检查存在 + 写入」在 modify_all 闭包内原子完成(后端全程持锁),
    // 杜绝旧「先 load 检查再 save」的 TOCTOU 竞态
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.routes.iter().any(|r| r.id == route_def.id) {
                anyhow::bail!(ConflictErr(format!("路由名称 [{}] 已存在", route_def.id)));
            }
            config.routes.push(route_def);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功添加新路由 [{}]，已保存到配置仓库", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

// 更新路由
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    let mut route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return bad_request(err_msg);
        }
    };

    // 前端路由表单不含插件:先取现有路由的插件配置,覆盖时保留
    // (此处 load 在锁外,仅用于插件回显;写入本身由 update_route_with 全程持锁原子完成)
    let config = load_config_or_err!(state);
    let Some(plugins) = config
        .routes
        .iter()
        .find(|r| r.id == route_id)
        .map(|r| r.plugins.clone())
    else {
        return not_found(format!("未找到要修改的路由: {}", route_id));
    };
    route_def.plugins = plugins;

    let result = state
        .config_store
        .update_route_with(
            &route_id,
            Box::new(move |route| {
                *route = route_def;
                Ok(())
            }),
        )
        .await;

    match result {
        Ok(true) => {
            log::info!("成功修改路由 [{}]，已保存到配置仓库", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Ok(false) => not_found(format!("未找到要修改的路由: {}", route_id)),
        Err(e) => map_store_err(e),
    }
}

// 删除路由
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    // 「检查存在 + 删除」在闭包内原子完成;不存在时抛 NotFound 标记 -> 404
    let route_id_for_log = route_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.routes.len();
            config.routes.retain(|r| r.id != route_id);
            if config.routes.len() == before {
                anyhow::bail!(NotFoundErr(format!("未找到要删除的路由: {}", route_id)));
            }
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功删除路由 [{}]，已保存到配置仓库", route_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 获取指定路由的插件列表（返回所有内置可用插件 + 该路由已启用的回显）
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    // 查找路由的已有插件配置
    let existing_plugins = config
        .routes
        .iter()
        .find(|r| r.id == route_id)
        .map(|r| r.plugins.clone())
        .unwrap_or_default();

    let mut response_plugins = Vec::new();
    for p_meta in BUILT_IN_PLUGINS {
        let route_plugin = existing_plugins.iter().find(|p| p.name == p_meta.name);
        let enabled = route_plugin.is_some();
        let priority = route_plugin.map(|p| p.order).unwrap_or(0);
        let config_yaml = route_plugin
            .and_then(|p| p.args.as_ref())
            .and_then(|args| serde_yaml::to_string(args).ok())
            .unwrap_or_default();

        response_plugins.push(serde_json::json!({
            "name": p_meta.name,
            "title": p_meta.title,
            "description": p_meta.description,
            "category": p_meta.category,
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
    // 插件参数 YAML 先行解析(400 提前失败,不进入写路径)
    let args: Option<serde_json::Value> = if payload.config_yaml.trim().is_empty() {
        None
    } else {
        serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml).ok()
    };
    let enabled = payload.enabled;
    let priority = payload.priority;

    // 嵌套修改走 update_route_with:闭包在后端保护域内执行(File 全程写锁),
    // 「读出路由 -> 改插件 -> 校验 -> 落盘」全程原子,
    // 不再像旧实现那样在锁外 load 再整条 save(与并发写之间存在丢失更新)
    let result = state
        .config_store
        .update_route_with(
            &route_id,
            Box::new(move |route| {
                // 先移除同名插件（无论启用还是禁用都重置）
                route.plugins.retain(|p| p.name != plugin_name);
                // 仅在启用时重新插入
                if enabled {
                    route.plugins.push(galax_router::PluginDefinition {
                        name: plugin_name,
                        args,
                        order: priority,
                    });
                }
                Ok(())
            }),
        )
        .await;

    match result {
        Ok(true) => {
            log::info!("成功更新路由 [{}] 的插件配置，已保存到配置仓库", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Ok(false) => not_found(format!("未找到路由: {}", route_id)),
        Err(e) => map_store_err(e),
    }
}

// 获取服务列表(通过服务发现客户端查询实时实例)
pub async fn get_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // discovery_client 由后台 Service 延迟注入,未注入窗口期返回空列表
    let discovery_client = match state.lb_registry.get_discovery_client() {
        Some(c) => c,
        None => {
            return Json(ApiResponse::success(Vec::<serde_json::Value>::new())).into_response();
        }
    };

    // 通过 discovery client 查询实时服务列表与来源类型(服务名 -> 来源客户端名称)
    let services_with_source = match discovery_client.get_services_with_source().await {
        Ok(list) => list,
        Err(e) => {
            log::error!("查询服务列表失败: {:?}", e);
            return Json(ApiResponse::success(Vec::<serde_json::Value>::new())).into_response();
        }
    };

    // 体验与性能优化：提前将服务列表转换为 Vec 并按服务名升序排序，避免无序迭代并省去循环内排序开销
    let mut services_list: Vec<(String, String)> = services_with_source.into_iter().collect();
    services_list.sort_by(|a, b| a.0.cmp(&b.0));

    // 获取内存中活跃的负载均衡器快照，用以查询真实的实例健康状态
    let active_balancers = state.gateway.lb_registry.get_active_balancers();

    let dynamic_config = load_config_or_err!(state);

    let mut services_response = Vec::new();
    for (svc_name, source_type) in services_list {
        let instances = match discovery_client.get_instances(&svc_name).await {
            Ok(list) => list,
            Err(e) => {
                log::warn!("查询服务 [{}] 实例失败: {:?}", svc_name, e);
                vec![]
            }
        };

        // 从内存中的负载均衡器中提取健康的节点
        let healthy_instance_ids: std::collections::HashSet<String> = active_balancers
            .get(&svc_name)
            .map(|lb| {
                lb.get_healthy_instances()
                    .iter()
                    .map(|i| i.instance_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let has_lb = active_balancers.contains_key(&svc_name);

        let endpoints: Vec<String> = instances
            .iter()
            .map(|i| format!("{}:{}", i.ip, i.port))
            .collect();
        let instance_json: Vec<serde_json::Value> = instances
            .iter()
            .map(|i| {
                // 如果已激活 LB，以 LB 内存里的健康检查结果为准；未激活则默认为 true
                let is_healthy = if has_lb {
                    healthy_instance_ids.contains(&i.instance_id)
                } else {
                    true
                };
                serde_json::json!({
                    "ip": i.ip,
                    "port": i.port,
                    "weight": i.weight,
                    "healthy": is_healthy,
                    "protocol": "HTTP"
                })
            })
            .collect();

        let (lb_policy, protocol, tls, health_check, timeout) =
            if let Some(svc_conf) = dynamic_config.services.get(&svc_name) {
                let s_str = protocol_to_scheme(svc_conf.protocol);
                (
                    svc_conf.lb_policy.clone(),
                    s_str.to_string(),
                    svc_conf.tls,
                    svc_conf.health_check.clone(),
                    svc_conf.timeout.clone(),
                )
            } else {
                (
                    "round_robin".to_string(),
                    "http".to_string(),
                    false,
                    None,
                    None,
                )
            };

        services_response.push(serde_json::json!({
            "name": svc_name,
            "port": instances.first().map(|i| i.port).unwrap_or(80),
            "namespace": "default",
            "type": source_type,
            "endpoints": endpoints,
            "instances": instance_json,
            "lbPolicy": lb_policy,
            "protocol": protocol,
            "tls": tls,
            "healthCheck": health_check,
            "timeout": timeout
        }));
    }

    Json(ApiResponse::success(services_response)).into_response()
}

pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfigPayload>,
) -> impl IntoResponse {
    let protocol = match payload.protocol.as_deref() {
        Some("h2") => galax_config::UpstreamProtocol::Http2,
        Some("websocket") => galax_config::UpstreamProtocol::WebSocket,
        _ => galax_config::UpstreamProtocol::Http,
    };

    let service = galax_config::ServiceConfig {
        lb_policy: payload.lb_policy.clone(),
        protocol,
        tls: payload.tls.unwrap_or(false),
        health_check: payload.health_check.clone(),
        timeout: payload.timeout.clone(),
    };

    match state
        .config_store
        .upsert_service(service_name.clone(), service)
        .await
    {
        Ok(_) => {
            log::info!(
                "成功更新服务 [{}] 的负载均衡配置，已存入配置仓库",
                service_name
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn get_global_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let dynamic_config = load_config_or_err!(state);

    // 内置的可用插件模板，从共享元数据生成
    let built_in_templates: Vec<serde_json::Value> = BUILT_IN_PLUGINS
        .iter()
        .map(|p_meta| {
            serde_json::json!({
                "name": p_meta.name,
                "title": p_meta.title,
                "description": p_meta.description,
                "category": p_meta.category,
                "builtIn": true
            })
        })
        .collect();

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

        if let Some(global_p) = dynamic_config
            .global_plugins
            .iter()
            .find(|gp| gp.name == name)
        {
            enabled = true;
            priority = global_p.order;
            if let Some(ref args) = global_p.args {
                if let Ok(y_str) = serde_yaml::to_string(args) {
                    config_yaml = y_str;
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
    for global_p in &dynamic_config.global_plugins {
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

    Json(ApiResponse::success(response_plugins)).into_response()
}

pub async fn update_global_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath(plugin_name): AxumPath<String>,
    Json(payload): Json<PluginConfigPayload>,
) -> impl IntoResponse {
    // enabled=true -> upsert(新增或整体替换);enabled=false -> 删除(幂等)
    let result = if payload.enabled {
        let args = if payload.config_yaml.trim().is_empty() {
            None
        } else {
            match serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml) {
                Ok(v) => Some(v),
                Err(e) => {
                    return bad_request(format!("YAML 格式解析失败: {}", e));
                }
            }
        };

        state
            .config_store
            .upsert_global_plugin(galax_router::PluginDefinition {
                name: plugin_name.clone(),
                args,
                order: payload.priority.unwrap_or(0),
            })
            .await
            .map(|_| ())
    } else {
        state.config_store.delete_global_plugin(&plugin_name).await
    };

    match result {
        Ok(()) => {
            log::info!(
                "成功更新全局插件 [{}] 状态，enabled={}",
                plugin_name,
                payload.enabled
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    let list: Vec<serde_json::Value> = config
        .domains
        .iter()
        .map(|d| {
            serde_json::json!({
                "name": d.host,
                "httpsMode": d.https_mode,
                "certIdentifier": d.certificate_id,
                // DomainConfig 暂无创建时间字段,返回空串由前端处理展示
                "createTime": ""
            })
        })
        .collect();

    Json(ApiResponse::success(list)).into_response()
}

pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainPayload>,
) -> impl IntoResponse {
    let https_mode = if payload.protocol == "https" {
        if payload.must_https {
            galax_config::HttpsMode::Force
        } else {
            galax_config::HttpsMode::On
        }
    } else {
        galax_config::HttpsMode::Off
    };

    // 前置检查绑定的证书是否存在(友好 400;后端 modify_all 的全量 validate 会再兜底)
    if let Some(cert_id) = &payload.cert_identifier {
        if !cert_id.is_empty() {
            let config = load_config_or_err!(state);
            if !config.certificates.iter().any(|c| &c.id == cert_id) {
                return bad_request(format!("关联证书 [{}] 不存在", cert_id));
            }
        }
    }

    let domain = galax_config::DomainConfig {
        host: payload.name.clone(),
        certificate_id: payload.cert_identifier.filter(|s| !s.is_empty()),
        https_mode,
    };

    // 存在就更新，不存在就插入(upsert 语义,后端锁内原子完成)
    match state.config_store.upsert_domain(domain).await {
        Ok(_) => {
            log::info!("成功保存域名配置 [{}] 到配置仓库", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    match state.config_store.delete_domain(&name).await {
        Ok(()) => {
            log::info!("成功从配置仓库删除域名 [{}]", name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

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
            // 兼容性优化：网关配置的证书(c.cert)可能是 PEM 格式的证书文本，也可能是本地证书文件的物理路径。
            // 首先尝试直接作为 PEM 字节解析；若失败（可能配置的是文件路径），则尝试从物理磁盘读取文件内容后再进行解析，
            // 从而自愈由于路径配置导致控制台无法解析有效期的问题。
            let mut x509_opt = openssl::x509::X509::from_pem(c.cert.as_bytes()).ok();
            if x509_opt.is_none() {
                if let Ok(content) = std::fs::read_to_string(c.cert.trim()) {
                    x509_opt = openssl::x509::X509::from_pem(content.as_bytes()).ok();
                }
            }
            if let Some(x509) = x509_opt {
                validity_start = x509.not_before().to_string();
                validity_end = x509.not_after().to_string();
            } else {
                // 解析失败(非 PEM 文本且非可读文件路径)返回空值,前端已兼容空值展示
                log::warn!("证书 [{}] 有效期解析失败,返回空值", c.id);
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
    let cert = galax_config::CertificateConfig {
        id: payload.name.clone(),
        cert: payload.cert.clone(),
        key: payload.key.clone(),
    };

    // 存在就更新，不存在就插入(upsert 语义,后端锁内原子完成)
    match state.config_store.upsert_certificate(cert).await {
        Ok(_) => {
            log::info!("成功保存证书 [{}] 到配置仓库", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    // 强引用完整性:「检查域名引用 + 删除」在 modify_all 闭包内原子完成,
    // 若还有域名绑定到该证书,拒绝删除以避免网关崩溃
    let id_for_log = id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config
                .domains
                .iter()
                .any(|d| d.certificate_id.as_ref() == Some(&id))
            {
                anyhow::bail!(ConflictErr(
                    "无法删除此证书：当前仍有域名与其绑定，请先修改域名的证书关联".to_string()
                ));
            }
            config.certificates.retain(|c| c.id != id);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功从配置仓库删除证书 [{}]", id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

fn get_label(label_map: &std::collections::HashMap<&str, &str>, key: &str) -> String {
    label_map.get(key).copied().unwrap_or_default().to_string()
}

fn get_gauge_i64(m: &prometheus::proto::Metric) -> i64 {
    m.get_gauge().get_value() as i64
}

fn get_gauge_u64(m: &prometheus::proto::Metric) -> u64 {
    m.get_gauge().get_value() as u64
}

fn get_counter_u64(m: &prometheus::proto::Metric) -> u64 {
    m.get_counter().get_value() as u64
}

fn parse_request_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> RequestMetric {
    RequestMetric {
        route: get_label(label_map, "route"),
        method: get_label(label_map, "method"),
        status: get_label(label_map, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_upstream_error_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> UpstreamErrorMetric {
    UpstreamErrorMetric {
        route: get_label(label_map, "route"),
        error_type: get_label(label_map, "error_type"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_plugin_short_circuit_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> PluginShortCircuitMetric {
    PluginShortCircuitMetric {
        route: get_label(label_map, "route"),
        plugin: get_label(label_map, "plugin"),
        status: get_label(label_map, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_request_duration_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> RequestDurationMetric {
    let route = get_label(label_map, "route");
    let method = get_label(label_map, "method");
    let hist = m.get_histogram();
    let count = hist.get_sample_count();
    let sum = hist.get_sample_sum();
    let avg_duration_ms = if count > 0 {
        (sum / count as f64) * 1000.0
    } else {
        0.0
    };
    RequestDurationMetric {
        route,
        method,
        count,
        sum,
        avg_duration_ms,
    }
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
                    active_requests = get_gauge_i64(m);
                }
                "galax_ws_active_connections" => {
                    ws_active_connections = get_gauge_i64(m);
                }
                "galax_routes_count" => {
                    routes_count = get_gauge_i64(m);
                }
                "galax_config_rebuild_failures" => {
                    config_rebuild_failures = get_counter_u64(m);
                }
                "galax_route_match_failures_total" => {
                    route_match_failures = get_counter_u64(m);
                }
                "process_cpu_seconds_total" => {
                    cpu_seconds_total = m.get_counter().get_value();
                }
                "process_resident_memory_bytes" => {
                    memory_resident_bytes = get_gauge_u64(m);
                }
                "process_virtual_memory_bytes" => {
                    memory_virtual_bytes = get_gauge_u64(m);
                }
                "process_open_fds" => {
                    open_fds = get_gauge_u64(m);
                }
                "process_max_fds" => {
                    max_fds = get_gauge_u64(m);
                }
                "galax_requests_total" => {
                    requests_total.push(parse_request_metric(m, &label_map));
                }
                "galax_upstream_errors_total" => {
                    upstream_errors.push(parse_upstream_error_metric(m, &label_map));
                }
                "galax_plugin_short_circuits_total" => {
                    plugin_short_circuits.push(parse_plugin_short_circuit_metric(m, &label_map));
                }
                "galax_request_duration_seconds" => {
                    request_duration.push(parse_request_duration_metric(m, &label_map));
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

// ==================== MCP 服务管理 API ====================

/// 获取 MCP 服务列表及其运行期 Tool 数量和健康状况
pub async fn get_mcp_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    #[derive(serde::Serialize)]
    struct McpServiceFrontendItem {
        id: String,
        enabled: bool,
        description: Option<String>,
        base_path: Option<String>,
        openapi: galax_config::OpenapiConfig,
        upstream: Option<String>,
        tool_count: usize,
        healthy: bool,
        error_msg: Option<String>,
    }

    let gw_state = state.gateway.state.load();
    let runtime_services = gw_state.mcp_registry.get_services_map();

    let items: Vec<McpServiceFrontendItem> = config
        .mcp_services
        .iter()
        .map(|svc| {
            let (tool_count, healthy, error_msg) = if let Some(rt) = runtime_services.get(&svc.id) {
                (rt.tools.len(), rt.enabled, None)
            } else {
                (0, false, Some("未就绪或解析规范文件失败".to_string()))
            };

            McpServiceFrontendItem {
                id: svc.id.clone(),
                enabled: svc.enabled,
                description: svc.description.clone(),
                base_path: svc.base_path.clone(),
                openapi: svc.openapi.clone(),
                upstream: svc.upstream.clone(),
                tool_count,
                healthy,
                error_msg,
            }
        })
        .collect();

    (StatusCode::OK, Json(ApiResponse::success(items))).into_response()
}

/// 新建 MCP 服务配置(严格 create 语义:拒绝重复与保留字)
pub async fn create_mcp_service(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    let svc_id = payload.id.clone();

    // 「存在性/保留字检查 + 写入」在 modify_all 闭包内原子完成
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(ConflictErr(format!("MCP 服务 ID [{}] 已存在", payload.id)));
            }
            if payload.id == "sse" || payload.id == "messages" {
                anyhow::bail!(ConflictErr(
                    "MCP 服务 ID 不能为保留字 'sse' 或 'messages'".to_string()
                ));
            }
            config.mcp_services.push(payload);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功添加新 MCP 服务 [{}]，已保存到配置仓库", svc_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 更新已有 MCP 服务配置
pub async fn update_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    // 「定位目标 + 新 id 冲突/保留字检查 + 替换」在闭包内原子完成(允许通过 payload.id 改名)
    let service_id_for_log = service_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let idx = match config.mcp_services.iter().position(|s| s.id == service_id) {
                Some(i) => i,
                None => {
                    anyhow::bail!(NotFoundErr(format!(
                        "未找到要修改的 MCP 服务: {}",
                        service_id
                    )));
                }
            };
            if payload.id != service_id && config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(ConflictErr(format!(
                    "新的 MCP 服务 ID [{}] 已存在",
                    payload.id
                )));
            }
            if payload.id == "sse" || payload.id == "messages" {
                anyhow::bail!(ConflictErr(
                    "MCP 服务 ID 不能为保留字 'sse' 或 'messages'".to_string()
                ));
            }
            config.mcp_services[idx] = payload;
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功更新 MCP 服务 [{}]", service_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 删除 MCP 服务配置
pub async fn delete_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    // 「检查存在 + 删除」在闭包内原子完成;不存在时抛 NotFound 标记 -> 404
    let service_id_for_log = service_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.mcp_services.len();
            config.mcp_services.retain(|s| s.id != service_id);
            if config.mcp_services.len() == before {
                anyhow::bail!(NotFoundErr(format!(
                    "未找到要删除的 MCP 服务: {}",
                    service_id
                )));
            }
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功删除 MCP 服务 [{}]", service_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 获取特定 MCP 服务运行时已成功解析加载的工具明细
pub async fn get_mcp_service_tools(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    let gw_state = state.gateway.state.load();
    let runtime_services = gw_state.mcp_registry.get_services_map();

    let tools = match runtime_services.get(&service_id) {
        Some(rt) => {
            #[derive(serde::Serialize)]
            struct ToolFrontendItem {
                name: String,
                description: String,
                input_schema: serde_json::Value,
            }

            let items: Vec<ToolFrontendItem> = rt
                .tools
                .iter()
                .map(|tool| ToolFrontendItem {
                    name: tool.tool_name.clone(),
                    description: tool.description.clone(),
                    input_schema: serde_json::to_value(&tool.input_schema).unwrap_or_default(),
                })
                .collect();
            items
        }
        None => vec![],
    };

    (StatusCode::OK, Json(ApiResponse::success(tools))).into_response()
}

// ==================== 服务发现源(discovery_sources)====================

/// 获取服务发现源列表,附带运行期是否已在 Composite 生效的状态。
pub async fn list_discovery_sources(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let config = load_config_or_err!(state);
    let active_ids: std::collections::HashSet<String> = state
        .lb_registry
        .get_discovery_client()
        .map(|c| c.client_ids().into_iter().collect())
        .unwrap_or_default();

    let items: Vec<serde_json::Value> = config
        .discovery_sources
        .iter()
        .map(|src| {
            serde_json::json!({
                "id": src.id(),
                "type": src.type_name(),
                "active": active_ids.contains(src.id()),
                "config": src,
            })
        })
        .collect();
    (StatusCode::OK, Json(ApiResponse::success(items))).into_response()
}

/// 新建服务发现源(严格 create:拒绝空 id 与重复 id)。
pub async fn create_discovery_source(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<galax_config::DiscoveryConfig>,
) -> impl IntoResponse {
    let id = payload.id().to_string();
    if id.is_empty() {
        return bad_request("发现源 id 不能为空".to_string());
    }
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.discovery_sources.iter().any(|s| s.id() == payload.id()) {
                anyhow::bail!(ConflictErr(format!("发现源 ID [{}] 已存在", payload.id())));
            }
            config.discovery_sources.push(payload);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            log::info!("成功添加发现源 [{}]", id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 更新服务发现源(允许通过 payload.id 改名,改名时检查新 id 不冲突)。
pub async fn update_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(payload): Json<galax_config::DiscoveryConfig>,
) -> impl IntoResponse {
    let source_id_for_log = source_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let idx = match config
                .discovery_sources
                .iter()
                .position(|s| s.id() == source_id.as_str())
            {
                Some(i) => i,
                None => {
                    anyhow::bail!(NotFoundErr(format!("未找到要修改的发现源: {}", source_id)));
                }
            };
            if payload.id() != source_id.as_str()
                && config.discovery_sources.iter().any(|s| s.id() == payload.id())
            {
                anyhow::bail!(ConflictErr(format!("发现源 ID [{}] 已存在", payload.id())));
            }
            config.discovery_sources[idx] = payload;
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            log::info!("成功更新发现源 [{}]", source_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 删除服务发现源。
pub async fn delete_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
) -> impl IntoResponse {
    let source_id_for_log = source_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.discovery_sources.len();
            config.discovery_sources.retain(|s| s.id() != source_id.as_str());
            if config.discovery_sources.len() == before {
                anyhow::bail!(NotFoundErr(format!("未找到要删除的发现源: {}", source_id)));
            }
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            log::info!("成功删除发现源 [{}]", source_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
