use galax_config::UpstreamProtocol;
use galax_model::{
    HeaderMatch, Predicates, RegexSpec, RouteDefinition, TimeoutConfig, UpstreamTarget,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use validator::Validate;

static ROUTE_NAME_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^[:cntrl:]]+$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendHeader {
    pub key: String,
    pub match_type: String,
    pub match_value: String,
}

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
    pub name: String,
    pub order: Option<i32>,
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_matcher: Option<HostMatcherRaw>,
    #[validate(length(min = 1, message = "路由匹配路径不能为空"))]
    pub paths: Vec<String>,
    pub methods: Vec<String>,
    pub headers: Vec<FrontendHeader>,
    #[serde(default)]
    pub queries: Vec<FrontendHeader>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
    pub timeout: Option<TimeoutConfig>,
    pub upstream_type: String,
    pub service_name: Option<String>,
    pub direct_host: Option<String>,
    pub is_websocket: bool,
    pub scheme: Option<String>,
    pub tls: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutePluginPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: i32,
}

pub fn protocol_to_scheme(protocol: UpstreamProtocol) -> &'static str {
    match protocol {
        UpstreamProtocol::Http => "http",
        UpstreamProtocol::Http2 => "h2",
        UpstreamProtocol::WebSocket => "websocket",
    }
}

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

fn is_plain_domain(d: &str) -> bool {
    !d.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '|' | '\\' | '*' | '^' | '$' | '[' | ']' | '{' | '}' | '?' | '+'
        )
    })
}

pub fn route_def_to_frontend(def: &RouteDefinition) -> FrontendRoute {
    let mut domains = Vec::new();
    let mut host_matcher = None;
    let mut headers = Vec::new();
    let mut queries = Vec::new();
    let mut methods = Vec::new();
    let mut paths = Vec::new();

    let pred = &def.predicates;

    if let Some(ref p_list) = pred.path {
        paths = p_list.clone();
    }

    if let Some(ref m_list) = pred.method {
        methods = m_list.clone();
    }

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
                                host_matcher = Some(HostMatcherRaw::Regex {
                                    pattern: format!("(?i)^{}(?::\\d{{1,5}})?$", regex::escape(v)),
                                });
                            } else {
                                domains.push(v.clone());
                            }
                        }
                    }
                    HeaderMatch::Prefix(v) => {
                        host_matcher = Some(HostMatcherRaw::Prefix { value: v.clone() });
                    }
                    HeaderMatch::Regex(re) => {
                        let pattern = re.pattern();
                        let convertible = pattern.starts_with('^')
                            && pattern.ends_with('$')
                            && !has_top_level_alternation(pattern);
                        let parsed = if convertible {
                            parse_domains_from_regex(pattern)
                        } else {
                            Vec::new()
                        };
                        if !parsed.is_empty() && parsed.iter().all(|d| is_plain_domain(d)) {
                            for d in parsed {
                                if !domains.contains(&d) {
                                    domains.push(d);
                                }
                            }
                        } else {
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

pub fn frontend_to_route_def(r: &FrontendRoute) -> Result<RouteDefinition, String> {
    r.validate().map_err(format_validation_errors)?;

    let (host, header) = build_header_and_host_predicates(r)?;
    let query = build_query_predicates(r)?;
    Ok(RouteDefinition {
        id: r.name.clone(),
        uri: build_upstream_uri(r)?,
        order: r.order.unwrap_or(0),
        predicates: Predicates {
            path: non_empty_option(&r.paths),
            method: non_empty_option(&r.methods),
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

type HeaderPredicateMap = HashMap<String, HeaderMatch>;
type HeaderHostPredicates = (Option<Vec<String>>, Option<HeaderPredicateMap>);

/// 将 validator 的多字段错误收敛为单条稳定中文消息。
fn format_validation_errors(errs: validator::ValidationErrors) -> String {
    let mut messages = Vec::new();
    for (field, errors) in errs.field_errors() {
        for error in errors {
            messages.push(match error.message.as_ref() {
                Some(message) => format!("{field}: {message}"),
                None => format!("{field}: 格式不正确"),
            });
        }
    }
    messages.join(", ")
}

/// 根据上游类型、协议和 TLS 设置构建规范化 URI。
fn build_upstream_uri(r: &FrontendRoute) -> Result<String, String> {
    match r.upstream_type.as_str() {
        "lb" => build_lb_uri(r),
        "direct" => build_direct_uri(r),
        other => Err(format!("不支持的目标服务类型: {other}")),
    }
}

/// 构建负载均衡服务 URI。
fn build_lb_uri(r: &FrontendRoute) -> Result<String, String> {
    let service_name = r.service_name.as_deref().unwrap_or("");
    if service_name.is_empty() {
        return Err("负载均衡模式下，目标微服务名称不能为空".to_string());
    }
    let scheme = r.scheme.as_deref().unwrap_or("http");
    let is_tls = r.tls.unwrap_or(false);
    validate_scheme(scheme)?;
    Ok(match (scheme, is_tls) {
        ("websocket", false) => format!("lb:ws://{service_name}"),
        ("websocket", true) => format!("lb:wss://{service_name}"),
        ("h2", false) => format!("lb:h2c://{service_name}"),
        ("h2", true) => format!("lb:h2://{service_name}"),
        (_, false) => format!("lb://{service_name}"),
        (_, true) => format!("lbs://{service_name}"),
    })
}

/// 构建静态直连 URI；已带显式 scheme 时保持用户原始输入。
fn build_direct_uri(r: &FrontendRoute) -> Result<String, String> {
    let host = r.direct_host.as_deref().unwrap_or("");
    if host.is_empty() {
        return Err("静态直连模式下，目标直连地址不能为空".to_string());
    }
    const EXPLICIT_SCHEMES: &[&str] =
        &["http://", "https://", "h2://", "h2c://", "ws://", "wss://"];
    if EXPLICIT_SCHEMES
        .iter()
        .any(|scheme| host.starts_with(scheme))
    {
        return Ok(host.to_string());
    }
    let scheme = r.scheme.as_deref().unwrap_or("http");
    let is_tls = r.tls.unwrap_or(false);
    validate_scheme(scheme)?;
    Ok(match (scheme, is_tls) {
        ("websocket", false) => format!("ws://{host}"),
        ("websocket", true) => format!("wss://{host}"),
        ("h2", false) => format!("h2c://{host}"),
        ("h2", true) => format!("h2://{host}"),
        (_, false) => format!("http://{host}"),
        (_, true) => format!("https://{host}"),
    })
}

/// 校验控制台支持的协议名称。
fn validate_scheme(scheme: &str) -> Result<(), String> {
    if matches!(scheme, "http" | "https" | "websocket" | "h2") {
        Ok(())
    } else {
        Err(format!("未知的协议类型: {scheme}"))
    }
}

fn non_empty_option<T: Clone>(values: &[T]) -> Option<Vec<T>> {
    (!values.is_empty()).then(|| values.to_vec())
}

/// 构建 Header 与 Host 断言，并把兼容旧前端的 Host Header 规则折叠为 Host 谓词。
fn build_header_and_host_predicates(r: &FrontendRoute) -> Result<HeaderHostPredicates, String> {
    let mut header_map = HashMap::new();
    let mut generic_host_rule = None;
    for rule in &r.headers {
        if rule.key.eq_ignore_ascii_case("Host") {
            generic_host_rule = Some(rule);
            continue;
        }
        header_map.insert(rule.key.clone(), build_header_match(rule, "请求头")?);
    }

    let mut domains = r.domains.clone();
    let mut host_matcher = r.host_matcher.clone();
    if let Some(rule) = generic_host_rule {
        apply_generic_host_rule(rule, &mut domains, &mut host_matcher);
    }
    let host = build_host_predicate(&domains, host_matcher, &mut header_map)?;
    let header = (!header_map.is_empty()).then_some(header_map);
    Ok((host, header))
}

/// 将旧版 Host Header 规则映射到 Host 谓词字段。
fn apply_generic_host_rule(
    rule: &FrontendHeader,
    domains: &mut Vec<String>,
    host_matcher: &mut Option<HostMatcherRaw>,
) {
    match rule.match_type.as_str() {
        "REGULAR" => {
            if host_matcher.is_none() {
                *host_matcher = Some(HostMatcherRaw::Regex {
                    pattern: rule.match_value.clone(),
                });
            }
        }
        "PRE" => {
            if host_matcher.is_none() {
                *host_matcher = Some(HostMatcherRaw::Prefix {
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

/// 生成 Host 域名列表和最终 Host Header 正则/前缀断言。
fn build_host_predicate(
    domains: &[String],
    host_matcher: Option<HostMatcherRaw>,
    header_map: &mut HeaderPredicateMap,
) -> Result<Option<Vec<String>>, String> {
    let host = if domains.is_empty() {
        None
    } else {
        if domains.iter().all(|domain| !domain.contains('*')) && host_matcher.is_none() {
            let escaped: Vec<String> = domains.iter().map(|domain| regex::escape(domain)).collect();
            let pattern = format!("(?i)^({})(?::\\d{{1,5}})?$", escaped.join("|"));
            let spec = RegexSpec::new(&pattern).map_err(|e| format!("域名正则编译失败: {e}"))?;
            header_map.insert("Host".to_string(), HeaderMatch::Regex(spec));
        }
        Some(domains.to_vec())
    };

    match host_matcher {
        Some(HostMatcherRaw::Regex { pattern }) => {
            let spec = RegexSpec::new(&pattern).map_err(|e| format!("域名正则编译失败: {e}"))?;
            header_map.insert("Host".to_string(), HeaderMatch::Regex(spec));
        }
        Some(HostMatcherRaw::Prefix { value }) => {
            header_map.insert("Host".to_string(), HeaderMatch::Prefix(value));
        }
        None => {}
    }
    Ok(host)
}

/// 构建 Query 断言映射。
fn build_query_predicates(
    r: &FrontendRoute,
) -> Result<Option<HashMap<String, HeaderMatch>>, String> {
    let mut query_map = HashMap::new();
    for rule in &r.queries {
        query_map.insert(rule.key.clone(), build_header_match(rule, "URL 参数")?);
    }
    Ok((!query_map.is_empty()).then_some(query_map))
}

/// 将前端匹配方式转换为后端 HeaderMatch。
fn build_header_match(rule: &FrontendHeader, target: &str) -> Result<HeaderMatch, String> {
    match rule.match_type.as_str() {
        "EQUAL" => Ok(HeaderMatch::Exact(rule.match_value.clone())),
        "PRE" => Ok(HeaderMatch::Prefix(rule.match_value.clone())),
        "REGULAR" => RegexSpec::new(&rule.match_value)
            .map(HeaderMatch::Regex)
            .map_err(|e| format!("{target}正则编译失败: {e}")),
        other => Err(format!("{target}规则未知的匹配方式: {other}")),
    }
}
