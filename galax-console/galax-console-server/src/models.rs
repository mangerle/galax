use galax_common::{
    HeaderMatch, Predicates, RegexSpec, RouteDefinition, TimeoutConfig, UpstreamTarget,
    UserDefinition, UserRole,
};
use galax_config::UpstreamProtocol;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use validator::Validate;

static ROUTE_NAME_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]+$").unwrap());

// ==================== 1. 定义与前端匹配的路由数据结构 ====================
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendHeader {
    pub key: String,
    pub match_type: String, // EQUAL, PRE, REGULAR
    pub match_value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct FrontendRoute {
    #[validate(
        length(min = 1, max = 50, message = "路由名称长度必须在 1 到 50 之间"),
        regex(
            path = "*ROUTE_NAME_REGEX",
            message = "路由名称只能包含字母、数字、下划线和中划线"
        )
    )]
    pub name: String, // 对应 RouteDefinition.id
    pub order: Option<i32>,   // 对应 RouteDefinition.order (数值越小越优先)
    pub domains: Vec<String>, // 对应 predicates.host(与 header["Host"] 互为同一断言的两处表达)
    #[validate(length(min = 1, message = "路由匹配路径不能为空"))]
    pub paths: Vec<String>, // 对应 predicates.path
    pub methods: Vec<String>, // 对应 predicates.method
    pub headers: Vec<FrontendHeader>, // 对应 predicates.header (排除 Host)
    #[serde(default)]
    pub queries: Vec<FrontendHeader>, // 对应 predicates.query
    pub strip_prefix: Option<usize>, // 对应 strip_prefix
    pub strip_index: Option<usize>, // 对应 strip_index
    pub timeout: Option<TimeoutConfig>, // 对应 timeout
    pub upstream_type: String, // "lb" 或 "direct"
    pub service_name: Option<String>, // lb 模式下的服务名
    pub direct_host: Option<String>, // direct 模式下的直连主机地址
    pub is_websocket: bool,   // 是否升级 WebSocket
    pub scheme: Option<String>, // 路由显式指定的协议类型 (http/h2/websocket)
    pub tls: Option<bool>,    // 路由显式指定的 TLS 状态 (true/false)
}

// ==================== 2. 核心转换函数 ====================

/// 将上游协议枚举映射为前端展示的 scheme 字符串(http/h2/websocket)。
pub fn protocol_to_scheme(protocol: UpstreamProtocol) -> &'static str {
    match protocol {
        UpstreamProtocol::Http => "http",
        UpstreamProtocol::Http2 => "h2",
        UpstreamProtocol::WebSocket => "websocket",
    }
}

/// 从 Host 正则表达式中反向提取还原干净的域名列表。
/// 处理锚点(^,$)、最外层捕获组括号((...))以及转义字符(\.)。
pub fn parse_domains_from_regex(pattern: &str) -> Vec<String> {
    let mut clean = pattern.trim_matches('"').trim();
    if let Some(stripped) = clean.strip_prefix('^') {
        clean = stripped;
    }
    if let Some(stripped) = clean.strip_suffix('$') {
        clean = stripped;
    }
    if clean.starts_with('(') && clean.ends_with(')') && clean.len() >= 2 {
        clean = &clean[1..clean.len() - 1];
    }

    clean
        .split('|')
        .map(|item| {
            let s = item.trim().trim_matches(|c| c == '(' || c == ')');
            s.replace("\\.", ".")
        })
        .filter(|s| !s.is_empty())
        .collect()
}

// 将网关路由定义转换为前端路由
pub fn route_def_to_frontend(def: &RouteDefinition) -> FrontendRoute {
    let mut domains = Vec::new();
    let mut headers = Vec::new();
    let mut queries = Vec::new();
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
    // predicates.host 是独立的域名断言字段(YAML 手写路由常用,支持 *.example.com
    // 通配语义),与 header["Host"] 表达同一断言;两者并集去重还原到 domains,
    // 保证任意写法在控制台编辑保存后都不丢 Host 限制(避免安全边界被无声扩大)。
    if let Some(ref host_list) = pred.host {
        for h in host_list {
            domains.push(h.clone());
        }
    }
    if let Some(ref h_map) = pred.header {
        for (k, matcher) in h_map {
            if k.eq_ignore_ascii_case("Host") {
                match matcher {
                    HeaderMatch::Exact(v) => {
                        if !domains.contains(v) {
                            domains.push(v.clone());
                        }
                    }
                    HeaderMatch::Prefix(v) => {
                        if !domains.contains(v) {
                            domains.push(v.clone());
                        }
                    }
                    HeaderMatch::Regex(re) => {
                        for d in parse_domains_from_regex(re.pattern()) {
                            if !domains.contains(&d) {
                                domains.push(d);
                            }
                        }
                    }
                }
            } else {
                let (match_type, match_value) = match matcher {
                    HeaderMatch::Exact(v) => ("EQUAL".to_string(), v.clone()),
                    HeaderMatch::Prefix(v) => ("PRE".to_string(), v.clone()),
                    HeaderMatch::Regex(re) => ("REGULAR".to_string(), re.pattern().to_string()),
                };
                headers.push(FrontendHeader {
                    key: k.clone(),
                    match_type,
                    match_value,
                });
            }
        }
    }

    // Query
    if let Some(ref q_map) = pred.query {
        for (k, matcher) in q_map {
            let (match_type, match_value) = match matcher {
                HeaderMatch::Exact(v) => ("EQUAL".to_string(), v.clone()),
                HeaderMatch::Prefix(v) => ("PRE".to_string(), v.clone()),
                HeaderMatch::Regex(re) => ("REGULAR".to_string(), re.pattern().to_string()),
            };
            queries.push(FrontendHeader {
                key: k.clone(),
                match_type,
                match_value,
            });
        }
    }

    // 处理 Upstream target 并转换类型
    let target = UpstreamTarget::parse(&def.uri);
    let (upstream_type, service_name, direct_host, is_tls, protocol) = match target {
        UpstreamTarget::LoadBalance {
            service_name,
            is_tls,
            protocol,
        } => ("lb".to_string(), Some(service_name), None, is_tls, protocol),
        UpstreamTarget::Direct {
            host,
            is_tls,
            protocol,
        } => ("direct".to_string(), None, Some(host), is_tls, protocol),
        // MCP 路由由网关自动生成,不出现在用户配置中,此处仅做穷尽匹配
        UpstreamTarget::Mcp => ("mcp".to_string(), None, None, false, UpstreamProtocol::Http),
    };

    let scheme_str = protocol_to_scheme(protocol).to_string();

    FrontendRoute {
        name: def.id.clone(),
        order: Some(def.order),
        domains,
        paths,
        methods,
        headers,
        queries,
        strip_prefix: def.strip_prefix,
        strip_index: def.strip_index,
        timeout: def.timeout.clone(),
        upstream_type,
        service_name,
        direct_host,
        is_websocket: protocol == UpstreamProtocol::WebSocket,
        scheme: Some(scheme_str),
        tls: Some(is_tls),
    }
}

// 将前端提交的数据转换为网关的路由定义
pub fn frontend_to_route_def(r: &FrontendRoute) -> Result<RouteDefinition, String> {
    r.validate().map_err(|errs| {
        let mut msg = Vec::new();
        for (field, errors) in errs.field_errors() {
            for err in errors {
                if let Some(ref m) = err.message {
                    msg.push(format!("{}: {}", field, m));
                } else {
                    msg.push(format!("{}: 格式不正确", field));
                }
            }
        }
        msg.join(", ")
    })?;

    // 提取前端提交的协议和 TLS，若无则回退为默认 http 与 false
    let is_tls = r.tls.unwrap_or(false);
    let scheme = r.scheme.as_deref().unwrap_or("http");

    let uri = match r.upstream_type.as_str() {
        "lb" => {
            let svc_name = r.service_name.as_deref().unwrap_or("");
            if svc_name.is_empty() {
                return Err("负载均衡模式下，目标微服务名称不能为空".to_string());
            }
            match (scheme, is_tls) {
                ("websocket", false) => format!("lb:ws://{}", svc_name),
                ("websocket", true) => format!("lb:wss://{}", svc_name),
                ("h2", false) => format!("lb:h2c://{}", svc_name),
                ("h2", true) => format!("lb:h2://{}", svc_name),
                (_, false) => format!("lb://{}", svc_name),
                (_, true) => format!("lbs://{}", svc_name),
            }
        }
        "direct" => {
            let host = r.direct_host.as_deref().unwrap_or("");
            if host.is_empty() {
                return Err("静态直连模式下，目标直连地址不能为空".to_string());
            }
            let schemes = ["http://", "https://", "h2://", "h2c://", "ws://", "wss://"];
            if schemes.iter().any(|s| host.starts_with(s)) {
                host.to_string()
            } else {
                // 与 lb 分支的 6 组合映射对齐:前端提交的 scheme/tls 不再被
                // 静默丢弃(旧实现直接补 http://,用户选 https/h2/ws 保存即降级,
                // 加载时 UI 显示回 http,属「保存即丢失」的静默数据丢弃)。
                let scheme = r.scheme.as_deref().unwrap_or("http");
                let is_tls = r.tls.unwrap_or(false);
                match (scheme, is_tls) {
                    ("websocket", false) => format!("ws://{host}"),
                    ("websocket", true) => format!("wss://{host}"),
                    ("h2", false) => format!("h2c://{host}"),
                    ("h2", true) => format!("h2://{host}"),
                    (_, false) => format!("http://{host}"),
                    (_, true) => format!("https://{host}"),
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

    // Host 断言:domains 同时写入 predicates.host 与 header["Host"],任一消费方
    // 都能看到,往返不丢断言。两者内容一致时路由匹配(header 断言 AND host 断言)
    // 语义不变,不会造成重复匹配:
    // - predicates.host 是权威字段(支持 *.example.com 通配、端口剥离、大小写不敏感);
    // - header["Host"] 是历史兼容形态(旧控制台只写这里)。
    // 含通配符(*)的域名无法用正则/精确匹配表达(转义后 '*' 成字面量,精确匹配
    // 永不命中),此时只写 predicates.host,避免生成必不命中的死断言。
    let host = if r.domains.is_empty() {
        None
    } else {
        if r.domains.iter().all(|d| !d.contains('*')) {
            let host_matcher = if r.domains.len() == 1 {
                HeaderMatch::Exact(r.domains[0].clone())
            } else {
                // 域名中的 '.' 等正则元字符必须转义:Host 是攻击者可控输入,
                // 不转义时 api.example.com 也能匹配 apiXexampleXcom 等任意字符,
                // 导致 Host 限制形同虚设(安全边界被无声扩大)
                let escaped_domains: Vec<String> =
                    r.domains.iter().map(|d| regex::escape(d)).collect();
                let re_str = format!("^({})$", escaped_domains.join("|"));
                let spec =
                    RegexSpec::new(&re_str).map_err(|e| format!("域名正则编译失败: {}", e))?;
                HeaderMatch::Regex(spec)
            };
            header_map.insert("Host".to_string(), host_matcher);
        }
        Some(r.domains.clone())
    };

    let header = if header_map.is_empty() {
        None
    } else {
        Some(header_map)
    };

    let mut query_map = HashMap::new();
    for q in &r.queries {
        let matcher = match q.match_type.as_str() {
            "EQUAL" => HeaderMatch::Exact(q.match_value.clone()),
            "PRE" => HeaderMatch::Prefix(q.match_value.clone()),
            "REGULAR" => {
                let spec = RegexSpec::new(&q.match_value)
                    .map_err(|e| format!("URL 参数正则编译失败: {}", e))?;
                HeaderMatch::Regex(spec)
            }
            _ => HeaderMatch::Exact(q.match_value.clone()),
        };
        query_map.insert(q.key.clone(), matcher);
    }

    let query = if query_map.is_empty() {
        None
    } else {
        Some(query_map)
    };

    Ok(RouteDefinition {
        id: r.name.clone(),
        uri,
        order: r.order.unwrap_or(0),
        predicates: Predicates {
            path,
            method,
            header,
            host,
            query,
        },
        plugins: Vec::new(),
        strip_prefix: r.strip_prefix,
        strip_index: r.strip_index,
        timeout: r.timeout.clone(),
    })
}

/// 路由级插件更新请求体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutePluginPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceConfigPayload {
    pub lb_policy: String,
    pub protocol: Option<String>,
    pub tls: Option<bool>,
    pub health_check: Option<galax_config::dynamic::HealthCheckConfig>,
    pub timeout: Option<TimeoutConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainPayload {
    pub name: String,
    pub protocol: String, // http 或 https
    pub cert_identifier: Option<String>,
    pub must_https: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificatePayload {
    pub name: String,
    pub cert: String,
    pub key: String,
}

// ==================== 3. 监控指标交互数据结构 ====================

#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMetric {
    pub route: String,
    pub method: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamErrorMetric {
    pub route: String,
    pub error_type: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginShortCircuitMetric {
    pub route: String,
    pub plugin: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDurationMetric {
    pub route: String,
    pub method: String,
    pub count: u64,
    pub sum: f64,
    pub avg_duration_ms: f64,
}

// ==================== 认证相关数据结构 ====================

/// 登录请求,与前端登录表单字段对齐。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    /// 用户名。
    pub username: String,
    /// 明文密码。
    pub password: String,
    /// 是否记住登录(延长会话有效期)。
    #[serde(default)]
    pub remember: bool,
}

/// 登录成功后返回的会话凭证与用户信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    /// 会话 token,前端存入 localStorage 并以 Bearer 形式回传。
    pub token: String,
    /// 当前登录用户信息。
    pub user: UserInfo,
}

/// 控制台用户信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInfo {
    pub username: String,
    pub display_name: String,
    /// 账户类型:"admin" 或 "user"。
    pub r#type: String,
    pub avatar_url: String,
    /// 网关数据面监听协议与端口(user 角色也能访问的接口,供前端拼接 MCP 接入地址,
    /// 避免硬编码端口与真实配置漂移)。
    pub gateway_protocol: String,
    pub gateway_port: u16,
}

impl UserInfo {
    /// 根据用户名、角色与网关数据面监听信息构造用户信息。
    ///
    /// 头像不再走外部 dicebear CDN:内网控制台每次页面加载向第三方请求会把
    /// 用户名与客户端 IP 暴露给外部,且引入对外部网络的运行时依赖。
    /// 前端在 `avatar_url` 为空时渲染首字母头像,零外部请求。
    pub fn from_username_and_role(
        username: &str,
        role: UserRole,
        gateway_protocol: &str,
        gateway_port: u16,
    ) -> Self {
        Self {
            username: username.to_string(),
            display_name: username.to_string(),
            r#type: match role {
                UserRole::Admin => "admin",
                UserRole::User => "user",
            }
            .to_string(),
            avatar_url: String::new(),
            gateway_protocol: gateway_protocol.to_string(),
            gateway_port,
        }
    }
}

// ==================== 用户管理 DTO ====================

/// 首次初始化请求:设置首个管理员用户名与密码。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRequest {
    pub username: String,
    pub password: String,
}

/// 创建用户请求。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub role: UserRole,
}

/// 更新用户请求(密码与角色均可选,至少填一项)。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserRequest {
    pub password: Option<String>,
    pub role: Option<UserRole>,
}

/// 用户列表展示视图(不含 password_hash)。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub username: String,
    pub role: UserRole,
    pub created_at: i64,
    pub updated_at: i64,
}

impl UserView {
    pub fn from_def(u: &UserDefinition) -> Self {
        Self {
            username: u.username.clone(),
            role: u.role,
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_valid_route() -> FrontendRoute {
        FrontendRoute {
            name: "test_route".to_string(),
            order: Some(0),
            domains: vec![],
            paths: vec!["/api".to_string()],
            methods: vec![],
            headers: vec![],
            queries: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            upstream_type: "lb".to_string(),
            service_name: Some("test-service".to_string()),
            direct_host: None,
            is_websocket: false,
            scheme: None,
            tls: None,
        }
    }

    #[test]
    fn test_frontend_route_validation_success() {
        let route = make_valid_route();
        assert!(route.validate().is_ok());
    }

    #[test]
    fn test_frontend_route_validation_empty_name() {
        let mut route = make_valid_route();
        route.name = "".to_string();
        let res = route.validate();
        assert!(res.is_err());
        let errs = res.unwrap_err();
        assert!(errs.field_errors().contains_key("name"));
    }

    #[test]
    fn test_frontend_route_validation_invalid_name_chars() {
        let mut route = make_valid_route();
        route.name = "test@route".to_string();
        let res = route.validate();
        assert!(res.is_err());
        let errs = res.unwrap_err();
        assert!(errs.field_errors().contains_key("name"));
    }

    #[test]
    fn test_frontend_route_validation_empty_paths() {
        let mut route = make_valid_route();
        route.paths = vec![];
        let res = route.validate();
        assert!(res.is_err());
        let errs = res.unwrap_err();
        assert!(errs.field_errors().contains_key("paths"));
    }

    #[test]
    fn test_frontend_to_route_def_error_formatting() {
        let mut route = make_valid_route();
        route.name = "invalid name".to_string(); // 包含空格
        route.paths = vec![];
        let res = frontend_to_route_def(&route);
        assert!(res.is_err());
        let err_msg = res.err().unwrap();
        assert!(err_msg.contains("name"));
        assert!(err_msg.contains("paths"));
    }

    #[test]
    fn test_frontend_to_route_def_escapes_domain_dots() {
        let mut route = make_valid_route();
        route.domains = vec![
            "api.example.com".to_string(),
            "api2.example.com".to_string(),
        ];
        let def = frontend_to_route_def(&route).unwrap();
        let host = def
            .predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .unwrap();
        match host {
            HeaderMatch::Regex(spec) => {
                assert!(spec.is_match("api.example.com"));
                assert!(spec.is_match("api2.example.com"));
                // 域名中的 '.' 未转义时 'apiXexampleXcom' 也会命中(任意字符),
                // 本用例锁定修复后的安全边界:Host 为攻击者可控输入,必须精确匹配
                assert!(!spec.is_match("apiXexampleXcom"));
            }
            _ => panic!("多域名应生成 Regex 匹配"),
        }
    }

    #[test]
    fn test_route_def_host_roundtrip_wildcard() {
        // YAML 手写路由常用 predicates.host(含 *.example.com 通配语义):
        // 控制台编辑保存后 Host 限制不得被静默删除
        let mut route = make_valid_route();
        route.domains = vec!["*.example.com".to_string()];
        let def = frontend_to_route_def(&route).unwrap();
        assert_eq!(def.predicates.host, Some(vec!["*.example.com".to_string()]));
        // 含通配符时不写 header["Host"]:正则/精确匹配无法表达通配语义,
        // 写入会生成必不命中的死断言
        assert!(
            def.predicates
                .header
                .as_ref()
                .and_then(|h| h.get("Host"))
                .is_none()
        );

        // 反向:predicates.host 还原到前端 domains
        let frontend = route_def_to_frontend(&def);
        assert_eq!(frontend.domains, vec!["*.example.com".to_string()]);
    }

    #[test]
    fn test_route_def_host_roundtrip_plain_domains() {
        // 普通域名:header["Host"] 与 predicates.host 双写,往返不丢断言也不重复
        let mut route = make_valid_route();
        route.domains = vec![
            "api.example.com".to_string(),
            "api2.example.com".to_string(),
        ];
        let def = frontend_to_route_def(&route).unwrap();
        assert_eq!(
            def.predicates.host,
            Some(vec![
                "api.example.com".to_string(),
                "api2.example.com".to_string()
            ])
        );
        assert!(
            def.predicates
                .header
                .as_ref()
                .and_then(|h| h.get("Host"))
                .is_some()
        );

        // 往返:predicates.host 与 header["Host"] 并集去重,domains 保持一致
        let frontend = route_def_to_frontend(&def);
        assert_eq!(
            frontend.domains,
            vec![
                "api.example.com".to_string(),
                "api2.example.com".to_string()
            ]
        );
    }

    #[test]
    fn test_parse_domains_from_regex() {
        // 1. 标准带括号与锚点的多域名正则
        assert_eq!(
            parse_domains_from_regex("^(example.com|api.example.com)$"),
            vec!["example.com", "api.example.com"]
        );

        // 2. 带转义符的正则表达式
        assert_eq!(
            parse_domains_from_regex("^(a\\.com|b\\.com)$"),
            vec!["a.com", "b.com"]
        );

        // 3. 单域名无括号正则
        assert_eq!(parse_domains_from_regex("^a\\.com$"), vec!["a.com"]);

        // 4. serde json 序列化的引号包装串
        assert_eq!(
            parse_domains_from_regex("\"^(a.com|b.com)$\""),
            vec!["a.com", "b.com"]
        );
    }
}
