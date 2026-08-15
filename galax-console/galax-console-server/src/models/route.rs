use galax_common::{
    HeaderMatch, Predicates, RegexSpec, RouteDefinition, TimeoutConfig, UpstreamTarget,
};
use galax_config::UpstreamProtocol;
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

    let is_tls = r.tls.unwrap_or(false);
    let scheme = r.scheme.as_deref().unwrap_or("http");

    let uri = match r.upstream_type.as_str() {
        "lb" => {
            let svc_name = r.service_name.as_deref().unwrap_or("");
            if svc_name.is_empty() {
                return Err("负载均衡模式下，目标微服务名称不能为空".to_string());
            }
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
                let scheme = r.scheme.as_deref().unwrap_or("http");
                let is_tls = r.tls.unwrap_or(false);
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
            other => return Err(format!("请求头规则未知的匹配方式: {other}")),
        };
        header_map.insert(h.key.clone(), matcher);
    }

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

    let host = if domains.is_empty() {
        None
    } else {
        if domains.iter().all(|d| !d.contains('*')) && host_matcher.is_none() {
            let escaped_domains: Vec<String> = domains.iter().map(|d| regex::escape(d)).collect();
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
