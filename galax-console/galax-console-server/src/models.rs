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

/// 路由名称(id)校验:与存储层 [`RouteDefinition::validate`](galax_common::validate_route_entity)
/// 的「非空」规则对齐——存储层不限制字符集与长度,YAML/MySQL 中完全合法的 id
/// (如 `user.api`、含点的灰度路由名、超 50 字符的内部长 id)若被前端正则拒绝,
/// 既有路由经控制台**编辑任意字段后保存必然失败**(往返死锁,只能手改配置源)。
/// 仍拒绝控制字符:路由 id 会进入日志、指标标签与插件缓存键,控制字符会造成
/// 日志/监控污染。长度上限放宽到 256(存储层无上限,仅防御性约束)。
static ROUTE_NAME_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^[:cntrl:]]+$").unwrap());

// ==================== 1. 定义与前端匹配的路由数据结构 ====================
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendHeader {
    pub key: String,
    pub match_type: String, // EQUAL, PRE, REGULAR
    pub match_value: String,
}

/// Host 断言中无法无损往返为普通域名列表的原始匹配器(非平凡正则、前缀匹配)。
///
/// YAML 手写路由的 `header["Host"]` 可能携带 `^(api|web)\.example\.com$`、
/// `^.*\.example\.com$` 等非平凡正则或前缀匹配,这些形态无法被
/// [`parse_domains_from_regex`] 无损拆成普通域名——拆分出的假域名会让路由
/// 静默失效(正则被改写)或放宽(前缀退化为精确)。作为不透明字段原样往返,
/// 控制台编辑保存后 Host 限制语义不变。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum HostMatcherRaw {
    Regex { pattern: String },
    Prefix { value: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct FrontendRoute {
    #[validate(
        length(min = 1, max = 256, message = "路由名称长度必须在 1 到 256 之间"),
        regex(
            path = "*ROUTE_NAME_REGEX",
            message = "路由名称不能为空且不能包含控制字符"
        )
    )]
    pub name: String, // 对应 RouteDefinition.id
    pub order: Option<i32>,   // 对应 RouteDefinition.order (数值越小越优先)
    pub domains: Vec<String>, // 对应 predicates.host(与 header["Host"] 互为同一断言的两处表达)
    /// 无法无损转为 domains 的原始 Host 匹配器(非平凡正则/前缀),原样往返。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_matcher: Option<HostMatcherRaw>,
    #[validate(length(min = 1, message = "路由匹配路径不能为空"))]
    pub paths: Vec<String>, // 对应 predicates.path
    pub methods: Vec<String>,         // 对应 predicates.method
    pub headers: Vec<FrontendHeader>, // 对应 predicates.header (排除 Host)
    #[serde(default)]
    pub queries: Vec<FrontendHeader>, // 对应 predicates.query
    pub strip_prefix: Option<usize>,  // 对应 strip_prefix
    pub strip_index: Option<usize>,   // 对应 strip_index
    pub timeout: Option<TimeoutConfig>, // 对应 timeout
    pub upstream_type: String,        // "lb" 或 "direct"
    pub service_name: Option<String>, // lb 模式下的服务名
    pub direct_host: Option<String>,  // direct 模式下的直连主机地址
    pub is_websocket: bool,           // 是否升级 WebSocket
    pub scheme: Option<String>,       // 路由显式指定的协议类型 (http/h2/websocket)
    pub tls: Option<bool>,            // 路由显式指定的 TLS 状态 (true/false)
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

/// 模式中是否存在括号深度 0 的 `|`(顶层交替)。
///
/// `^(api|web)$` 的 `|` 在括号内(深度 1),锚点作用于整体,可无损拆解为
/// 普通域名;`^api|web$` 的 `|` 在顶层——锚点只作用于单个分支(「以 api
/// 开头或 web 结尾」),拆解为精确域名会收窄语义。转义括号(`\(`)会被误计
/// 深度,方向是保守拒绝(保持原始正则往返),不改变语义。
fn has_top_level_alternation(pattern: &str) -> bool {
    let mut depth = 0i32;
    for c in pattern.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            '|' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// 域名是否可在 `domains` 与 `header["Host"]` 正则之间**无损**双向转换。
///
/// 含正则元字符(括号/管道/反斜杠/星号/锚点/字符类/量词)的解析产物无法由
/// 普通域名表达——保存时会生成语义被改写(假域名)或放宽(元字符被转义为
/// 字面量)的断言,必须走 [`HostMatcherRaw`] 原样往返。`*` 同样视为不可损:
/// `^\*\.example\.com$` 匹配的是字面量 `*.example.com`,与 predicates.host
/// 的通配语义并不等价。
fn is_plain_domain(d: &str) -> bool {
    !d.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '|' | '\\' | '*' | '^' | '$' | '[' | ']' | '{' | '}' | '?' | '+'
        )
    })
}

// 将网关路由定义转换为前端路由
pub fn route_def_to_frontend(def: &RouteDefinition) -> FrontendRoute {
    let mut domains = Vec::new();
    let mut host_matcher = None;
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
                            if domains.iter().any(|d| d.contains('*')) {
                                // 通配与精确并存:predicates.host 是 OR 语义,把精确值
                                // 并入 domains 会丢失 AND 约束(任何子域都放行,安全边界
                                // 无声扩大)。精确值转为 Regex 原样保留 AND 语义;
                                // (?i)+可选端口与 host 谓词(剥端口、大小写不敏感)对齐,
                                // 避免约束被收窄(见下方派生正则的同类注释)。
                                host_matcher = Some(HostMatcherRaw::Regex {
                                    pattern: format!("(?i)^{}(?::\\d{{1,5}})?$", regex::escape(v)),
                                });
                            } else {
                                domains.push(v.clone());
                            }
                        }
                    }
                    HeaderMatch::Prefix(v) => {
                        // 前缀匹配无法用普通域名表达(保存会退化为 Exact,路由静默
                        // 失效/放宽):作为不透明匹配器原样往返
                        host_matcher = Some(HostMatcherRaw::Prefix { value: v.clone() });
                    }
                    HeaderMatch::Regex(re) => {
                        let pattern = re.pattern();
                        // 仅「^...$ 完整锚定且交替符都在括号内」的正则可无损拆解:
                        // - 未锚定正则(如 "api|web",匹配任意含该子串的 host)拆解
                        //   为精确域名会从「包含匹配」收窄为「精确相等」,路由
                        //   静默失效/放宽(roundtrip 语义被改写);
                        // - 顶层交替(如 "^api|web$",锚点只作用于单个分支)同理。
                        // 两者都作为原始正则原样往返,Host 限制语义不变。
                        let convertible = pattern.starts_with('^')
                            && pattern.ends_with('$')
                            && !has_top_level_alternation(pattern);
                        let parsed = if convertible {
                            parse_domains_from_regex(pattern)
                        } else {
                            Vec::new()
                        };
                        if !parsed.is_empty() && parsed.iter().all(|d| is_plain_domain(d)) {
                            // 可无损解析(^(a|b)$ 家族):转为普通域名(旧行为)
                            for d in parsed {
                                if !domains.contains(&d) {
                                    domains.push(d);
                                }
                            }
                        } else {
                            // 非平凡正则(未锚定 / 顶层交替 / ^(api|web)\.example\.com$ /
                            // ^.*\.example\.com$):拆分出的假域名会让路由静默失效,
                            // 原样往返
                            host_matcher = Some(HostMatcherRaw::Regex {
                                pattern: pattern.to_string(),
                            });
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
        host_matcher,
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
            // 未知 scheme 显式拒绝:旧实现静默落到 lb://,前端传参错误
            // (拼写/新协议枚举)保存后断言语义被改写且无任何提示。
            if !matches!(scheme, "http" | "https" | "websocket" | "h2") {
                return Err(format!("未知的协议类型: {scheme}"));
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
                // 未知 scheme 显式拒绝(与 lb 分支同口径,见上)
                if !matches!(scheme, "http" | "https" | "websocket" | "h2") {
                    return Err(format!("未知的协议类型: {scheme}"));
                }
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

    // 通用 header 循环:Host 键排除——Host 断言统一由下方 domains / host_matcher
    // 权威派生,避免 header_map 中出现大小写不同的 "host" 与 "Host" 两个条目
    // (数据面 AND 匹配,值不同时路由永不命中);历史兼容形态(旧控制台把 Host
    // 规则写在通用 header 里)在此并入权威派生。
    let mut generic_host_rule: Option<&FrontendHeader> = None;
    for h in &r.headers {
        if h.key.eq_ignore_ascii_case("Host") {
            generic_host_rule = Some(h);
            continue;
        }
        let matcher = match h.match_type.as_str() {
            "EQUAL" => HeaderMatch::Exact(h.match_value.clone()),
            "PRE" => HeaderMatch::Prefix(h.match_value.clone()),
            "REGULAR" => {
                let spec = RegexSpec::new(&h.match_value)
                    .map_err(|e| format!("请求头正则编译失败: {}", e))?;
                HeaderMatch::Regex(spec)
            }
            // 未知 match_type 显式报错:旧实现静默降级为 Exact,前端/API
            // 传参错误(如 "Exact" 大小写、拼写)保存后断言语义被改写。
            other => return Err(format!("请求头规则未知的匹配方式: {other}")),
        };
        header_map.insert(h.key.clone(), matcher);
    }

    // Host 权威派生:host_matcher(不透明原样往返)优先;
    // 历史兼容的通用 header Host 规则并入;仅剩普通域名时走派生。
    let mut domains = r.domains.clone();
    let mut host_matcher = r.host_matcher.clone();
    if let Some(rule) = generic_host_rule {
        match rule.match_type.as_str() {
            "REGULAR" => {
                if host_matcher.is_none() {
                    host_matcher = Some(HostMatcherRaw::Regex {
                        pattern: rule.match_value.clone(),
                    });
                }
            }
            "PRE" => {
                if host_matcher.is_none() {
                    host_matcher = Some(HostMatcherRaw::Prefix {
                        value: rule.match_value.clone(),
                    });
                }
            }
            _ => {
                if !domains.contains(&rule.match_value) {
                    domains.push(rule.match_value.clone());
                }
            }
        }
    }

    // Host 断言:domains 写入 predicates.host(权威字段,支持 *.example.com 通配、
    // 端口剥离、大小写不敏感);header["Host"] 由 host_matcher(原样往返)或
    // domains(派生)填写,任一消费方都能看到,往返不丢断言。两者内容一致时
    // 路由匹配(header 断言 AND host 断言)语义不变,不会造成重复匹配。
    // 含通配符(*)的域名无法用正则/精确匹配表达(转义后 '*' 成字面量,精确匹配
    // 永不命中),此时只写 predicates.host,避免生成必不命中的死断言。
    //
    // 派生正则必须与 host 谓词语义对齐:host 谓词匹配剥端口、大小写不敏感
    // (galax-router clean_host_port + eq_ignore_ascii_case)。若派生为大小写
    // 敏感、含端口的 Exact/Regex,路由经控制台一次编辑保存即静默失效——
    // 大写/混合大小写域名(host 谓词命中)与带显式端口客户端(host 谓词剥端口
    // 通过)全部 404。统一生成 (?i) 大小写不敏感、端口可选的正则。
    let host = if domains.is_empty() {
        None
    } else {
        // 存在 host_matcher 时 header["Host"] 由其原样表达,domains 不再派生,
        // 否则派生条目会覆盖原匹配器语义(非平凡正则/前缀被降级)
        if domains.iter().all(|d| !d.contains('*')) && host_matcher.is_none() {
            // 域名中的 '.' 等正则元字符必须转义:Host 是攻击者可控输入,
            // 不转义时 api.example.com 也能匹配 apiXexampleXcom 等任意字符,
            // 导致 Host 限制形同虚设(安全边界被无声扩大)
            let escaped_domains: Vec<String> = domains.iter().map(|d| regex::escape(d)).collect();
            // (?i):与 host 谓词的大小写不敏感语义一致;
            // (?::\d{1,5})?:显式端口(≤65535)对 host 谓词无害(剥端口),派生断言必须兼容
            let re_str = format!("(?i)^({})(?::\\d{{1,5}})?$", escaped_domains.join("|"));
            let spec = RegexSpec::new(&re_str).map_err(|e| format!("域名正则编译失败: {}", e))?;
            header_map.insert("Host".to_string(), HeaderMatch::Regex(spec));
        }
        Some(domains.clone())
    };
    match host_matcher {
        Some(HostMatcherRaw::Regex { pattern }) => {
            let spec = RegexSpec::new(&pattern).map_err(|e| format!("域名正则编译失败: {}", e))?;
            header_map.insert("Host".to_string(), HeaderMatch::Regex(spec));
        }
        Some(HostMatcherRaw::Prefix { value }) => {
            header_map.insert("Host".to_string(), HeaderMatch::Prefix(value));
        }
        None => {}
    }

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
            // 未知 match_type 显式报错(与请求头规则同口径,见上)
            other => return Err(format!("URL 参数规则未知的匹配方式: {other}")),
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
            host_matcher: None,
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
        // 控制字符(如 \u{1})会污染日志/指标标签/插件缓存键,必须拒绝
        let mut route = make_valid_route();
        route.name = "test\u{1}route".to_string();
        let res = route.validate();
        assert!(res.is_err());
        let errs = res.unwrap_err();
        assert!(errs.field_errors().contains_key("name"));
    }

    /// 回归:路由名校验与存储层 id 规则对齐——含 '.' 与超 50 字符的合法 id
    /// (YAML/MySQL 可存在)必须能保存,否则既有路由编辑任意字段即保存失败
    /// (往返死锁,只能手改配置源)。
    #[test]
    fn test_frontend_route_validation_accepts_storage_valid_ids() {
        let mut route = make_valid_route();
        // 含点 id(如多级服务名)
        route.name = "user.api.v2".to_string();
        assert!(
            route.validate().is_ok(),
            "含点 id 必须通过校验(存储层仅要求非空)"
        );
        // 超 50 字符长 id
        route.name = "v1_internal_gateway_route_with_a_very_long_name_over_fifty_chars_1234567890"
            .to_string();
        assert!(
            route.validate().is_ok(),
            "超 50 字符的存储层合法 id 必须通过校验"
        );
        // 非 ASCII(中文 id)同样通过(存储层不限制)
        route.name = "用户服务-路由".to_string();
        assert!(route.validate().is_ok());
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
        route.name = "invalid\u{1}name".to_string(); // 控制字符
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

    /// 构造一个带 header["Host"] 正则的路由定义。
    fn route_with_host_header(matcher: HeaderMatch) -> RouteDefinition {
        let route = make_valid_route();
        let def = frontend_to_route_def(&route).unwrap();
        let mut pred = def.predicates;
        let mut header = pred.header.unwrap_or_default();
        header.insert("Host".to_string(), matcher);
        pred.header = Some(header);
        RouteDefinition {
            id: pred_path_route_id(),
            uri: "lb://test-service".to_string(),
            order: 0,
            predicates: pred,
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        }
    }

    fn pred_path_route_id() -> String {
        "test_route".to_string()
    }

    /// 回归:非平凡 Host 正则经控制台往返后必须保持语义不变,
    /// 不得拆成假域名导致路由静默失效。
    #[test]
    fn test_host_regex_roundtrip_preserved() {
        // ^(api|web)\.example\.com$:旧实现拆成 ["api", "web).example.com"],
        // 保存后生成 ^(api|web\)\.example\.com)$,api.example.com 不再命中
        let re = RegexSpec::new(r"^(api|web)\.example\.com$").unwrap();
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
        assert!(
            frontend.domains.is_empty(),
            "非平凡正则不得拆成假域名,实际 domains: {:?}",
            frontend.domains
        );
        let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
            panic!("应保留原始正则");
        };
        assert_eq!(pattern, r"^(api|web)\.example\.com$");

        // 保存:header["Host"] 必须仍是同一正则,且真实主机可命中
        let def = frontend_to_route_def(&frontend).unwrap();
        let host = def
            .predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .unwrap();
        match host {
            HeaderMatch::Regex(spec) => {
                assert!(spec.is_match("api.example.com"));
                assert!(spec.is_match("web.example.com"));
                assert!(!spec.is_match("apiXexampleXcom"));
            }
            _ => panic!("非平凡正则应原样保留为 Regex"),
        }
    }

    /// 回归:^.*\.example\.com$ 这类任意前缀正则同样原样往返。
    #[test]
    fn test_host_regex_any_prefix_roundtrip_preserved() {
        let re = RegexSpec::new(r"^.*\.example\.com$").unwrap();
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
        assert!(frontend.domains.is_empty());
        let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
            panic!("应保留原始正则");
        };
        assert_eq!(pattern, r"^.*\.example\.com$");
        let def = frontend_to_route_def(&frontend).unwrap();
        let host = def
            .predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .unwrap();
        match host {
            HeaderMatch::Regex(spec) => {
                assert!(spec.is_match("a.example.com"));
                assert!(spec.is_match("a.b.example.com"));
            }
            _ => panic!("应保留为 Regex"),
        }
    }

    /// 回归:Host 前缀匹配不得退化为 Exact(旧实现保存后路由静默失效)。
    #[test]
    fn test_host_prefix_roundtrip_preserved() {
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Prefix(
            "api.".to_string(),
        )));
        let HostMatcherRaw::Prefix { value } = frontend.host_matcher.clone().unwrap() else {
            panic!("前缀匹配应原样往返");
        };
        assert_eq!(value, "api.");

        let def = frontend_to_route_def(&frontend).unwrap();
        let host = def
            .predicates
            .header
            .as_ref()
            .and_then(|h| h.get("Host"))
            .unwrap();
        match host {
            HeaderMatch::Prefix(v) => assert_eq!(v, "api."),
            _ => panic!("前缀匹配应保留为 Prefix,实际: {:?}", host),
        }
    }

    /// 可无损解析的 ^(a|b)$ 家族仍按旧行为转为普通域名。
    #[test]
    fn test_host_regex_simple_alternation_still_domains() {
        let re = RegexSpec::new(r"^(a\.com|b\.com)$").unwrap();
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
        assert_eq!(frontend.domains, vec!["a.com", "b.com"]);
        assert!(frontend.host_matcher.is_none());
    }

    /// 回归:未锚定的 Host 正则(如 "api|web",匹配任意含该子串的 host)不得
    /// 拆解为精确域名——保存后从「包含匹配」收窄为「精确相等」,路由静默
    /// 失效/放宽。必须作为原始正则原样往返。
    #[test]
    fn test_host_regex_unanchored_preserved_raw() {
        let re = RegexSpec::new(r"api|web").unwrap();
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
        assert!(
            frontend.domains.is_empty(),
            "未锚定正则不得拆解为域名,实际: {:?}",
            frontend.domains
        );
        assert!(
            matches!(
                frontend.host_matcher,
                Some(HostMatcherRaw::Regex { ref pattern }) if pattern == "api|web"
            ),
            "未锚定正则必须原样往返,实际: {:?}",
            frontend.host_matcher
        );
    }

    /// 回归:部分锚定(顶层交替,锚点只作用于单个分支)同样不得拆解——
    /// "^api|web$" 语义是「以 api 开头或 web 结尾」,拆解为精确域名会收窄。
    #[test]
    fn test_host_regex_top_level_alternation_preserved_raw() {
        let re = RegexSpec::new(r"^api|web$").unwrap();
        let frontend = route_def_to_frontend(&route_with_host_header(HeaderMatch::Regex(re)));
        assert!(
            frontend.domains.is_empty(),
            "顶层交替正则不得拆解为域名,实际: {:?}",
            frontend.domains
        );
        assert!(
            matches!(
                frontend.host_matcher,
                Some(HostMatcherRaw::Regex { ref pattern }) if pattern == "^api|web$"
            ),
            "顶层交替正则必须原样往返,实际: {:?}",
            frontend.host_matcher
        );
    }

    /// 回归:predicates.host 通配与 header["Host"] 精确并存时,精确约束不得并入
    /// domains 而丢失(host 谓词 OR 语义会把安全边界无声扩大为任意子域)。
    #[test]
    fn test_wildcard_host_with_exact_header_preserved() {
        // YAML 手写路由:host 通配 + header Exact——数据面 AND,只放行 api.example.com
        let route = make_valid_route();
        let mut def = frontend_to_route_def(&route).unwrap();
        let mut pred = def.predicates;
        pred.host = Some(vec!["*.example.com".to_string()]);
        let mut header = pred.header.unwrap_or_default();
        header.insert(
            "Host".to_string(),
            HeaderMatch::Exact("api.example.com".to_string()),
        );
        pred.header = Some(header);
        def.predicates = pred;

        // 往返:精确值不得并入 domains(那会把 AND 降级为 OR)
        let frontend = route_def_to_frontend(&def);
        assert_eq!(
            frontend.domains,
            vec!["*.example.com".to_string()],
            "精确值不得并入 domains,否则任意子域被放行"
        );
        // 精确约束以 Regex 原样保留(AND 语义不变)
        let HostMatcherRaw::Regex { pattern } = frontend.host_matcher.clone().unwrap() else {
            panic!("通配+精确并存时应生成 Regex host_matcher");
        };
        assert_eq!(pattern, r"(?i)^api\.example\.com(?::\d{1,5})?$");

        // 保存后数据面语义:host 谓词(通配)+ header 断言(精确)均保留
        let def2 = frontend_to_route_def(&frontend).unwrap();
        assert_eq!(
            def2.predicates.host,
            Some(vec!["*.example.com".to_string()])
        );
        match def2.predicates.header.as_ref().and_then(|h| h.get("Host")) {
            Some(HeaderMatch::Regex(spec)) => {
                assert!(spec.is_match("api.example.com"));
                assert!(spec.is_match("API.Example.Com"));
                assert!(spec.is_match("api.example.com:8080"));
                assert!(!spec.is_match("evil.example.com"));
                assert!(!spec.is_match("notapi.example.com"));
            }
            other => panic!("应保留精确约束为 Regex,实际: {:?}", other),
        }
    }

    /// 回归:纯 host 谓词路由经控制台往返后派生 header["Host"] 断言必须与
    /// host 谓词语义一致(剥端口、大小写不敏感)——否则大写/带端口客户端
    /// 全部 404,路由经一次编辑即静默失效。
    #[test]
    fn test_derived_host_header_matches_host_predicate_semantics() {
        let mut route = make_valid_route();
        route.domains = vec!["Api.Example.com".to_string()]; // 混合大小写
        let def = frontend_to_route_def(&route).unwrap();

        // host 谓词保留原值(数据面大小写不敏感)
        assert_eq!(
            def.predicates.host,
            Some(vec!["Api.Example.com".to_string()])
        );
        // 派生断言:小写命中、带端口命中、大小写不敏感,与 host 谓词一致
        match def.predicates.header.as_ref().and_then(|h| h.get("Host")) {
            Some(HeaderMatch::Regex(spec)) => {
                assert!(spec.is_match("api.example.com"));
                assert!(spec.is_match("API.EXAMPLE.COM"));
                assert!(spec.is_match("api.example.com:8080"));
                assert!(!spec.is_match("apiXexampleXcom"));
                assert!(!spec.is_match("evil.example.com"));
            }
            other => panic!("派生断言应为 Regex,实际: {:?}", other),
        }
    }

    /// 回归:通用 headers 里的小写 host 规则并入权威派生,
    /// 不得与派生条目并存(数据面 AND 匹配下路由永不命中)。
    #[test]
    fn test_generic_host_header_rule_folded() {
        let mut route = make_valid_route();
        route.headers.push(FrontendHeader {
            key: "host".to_string(),
            match_type: "EQUAL".to_string(),
            match_value: "api.example.com".to_string(),
        });
        let def = frontend_to_route_def(&route).unwrap();
        let header = def.predicates.header.unwrap();
        assert!(
            header
                .keys()
                .filter(|k| k.eq_ignore_ascii_case("host"))
                .count()
                == 1,
            "header_map 中只能有一个 Host 条目(大小写不敏感)"
        );
        // 派生断言为 (?i) 正则(与 host 谓词剥端口、大小写不敏感语义一致)
        match header.get("Host") {
            Some(HeaderMatch::Regex(spec)) => {
                assert!(spec.is_match("api.example.com"));
                assert!(spec.is_match("API.EXAMPLE.COM"));
                assert!(spec.is_match("api.example.com:8080"));
            }
            other => panic!("派生断言应为 Regex,实际: {:?}", other),
        }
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
