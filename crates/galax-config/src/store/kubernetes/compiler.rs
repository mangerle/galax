//! Kubernetes Gateway API (`Gateway` + `HTTPRoute`) 到 Galax [`DynamicConfig`] 的纯函数编译器。
//!
//! # 设计原理（Why）
//! 将 K8s CRD 翻译隔离为无网络 I/O 的纯函数，带来两点核心优势：
//! 1. 路由 ID 与排序完全确定性，相同 K8s 资源集合编译出的 [`DynamicConfig`] 严格相等，
//!    防止无实质变更时触发数据面路由树重建。
//! 2. 所有边界场景（Host 交集、PathPrefix/Exact、Header/Query 正则、过滤器转换、权重主上游选择）
//!    均可由纯单元测试全覆盖。

use std::collections::{HashMap, HashSet};

use galax_model::{
    DiscoveryConfig, DynamicConfig, HeaderMatch, PluginDefinition, Predicates, RegexSpec,
    RouteDefinition, RuntimeConfig, SecretString,
};
use serde_json::json;

use super::model::{
    GatewayResource, HttpBackendRef, HttpHeaderFilter, HttpHeaderMatch, HttpPathMatch,
    HttpQueryParamMatch, HttpRouteFilter, HttpRouteMatch, HttpRouteResource,
};

/// Gateway API 编译选项。
pub(super) struct CompileOptions {
    pub gateway_class_name: String,
    pub gateway_name: Option<String>,
    pub namespace: Option<String>,
    pub api_server: Option<String>,
    pub bearer_token: Option<SecretString>,
    pub ca_cert_path: Option<String>,
    pub insecure_skip_tls_verify: bool,
    pub auto_register_discovery: bool,
}

/// 匹配到的目标 Gateway 索引条目。
struct MatchedGateway {
    /// listener 级别域名列表（若某 listener 未限定 hostname 则为 None，表示通配）。
    listener_hosts: HashMap<String, Option<String>>,
    all_hosts: Vec<String>,
    has_wildcard_listener: bool,
}

/// 将 K8s `Gateway` 与 `HTTPRoute` 列表编译为标准 Galax [`DynamicConfig`]。
pub(super) fn compile_gateway_api_to_config(
    gateways: &[GatewayResource],
    httproutes: &[HttpRouteResource],
    opts: &CompileOptions,
) -> DynamicConfig {
    let matched_gateways = index_target_gateways(gateways, opts);
    let mut routes = Vec::new();

    // 确定性排序 HTTPRoute，确保生成的 RouteDefinition 顺序与 order 稳定
    let mut sorted_routes: Vec<&HttpRouteResource> = httproutes.iter().collect();
    sorted_routes.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });

    let mut order_seq = 0i32;
    for hr in sorted_routes {
        let hr_ns = effective_namespace(&hr.metadata.namespace);
        let Some(gateway_hosts) = match_parent_gateways(hr, hr_ns, &matched_gateways) else {
            continue;
        };

        let effective_hosts = resolve_effective_hosts(&hr.spec.hostnames, &gateway_hosts);
        for (rule_idx, rule) in hr.spec.rules.iter().enumerate() {
            let Some(uri) = select_primary_backend_uri(hr_ns, &rule.backend_refs) else {
                continue;
            };

            let plugins = compile_filters_to_plugins(hr_ns, &rule.filters);
            let strip_prefix_override = detect_replace_prefix_root(&rule.filters);
            let default_matches = [HttpRouteMatch::default()];
            let matches: &[HttpRouteMatch] = if rule.matches.is_empty() {
                &default_matches
            } else {
                &rule.matches
            };

            for (match_idx, m) in matches.iter().enumerate() {
                let (path_pattern, matched_prefix_segments) = compile_path_match(m.path.as_ref());
                let predicates = compile_predicates(m, &effective_hosts, path_pattern);
                let strip_prefix = if strip_prefix_override && matched_prefix_segments > 0 {
                    Some(matched_prefix_segments)
                } else {
                    None
                };

                let route_id = format!("k8s-{hr_ns}-{}-r{rule_idx}-m{match_idx}", hr.metadata.name);
                routes.push(RouteDefinition {
                    id: route_id,
                    uri: uri.clone(),
                    order: order_seq,
                    predicates,
                    plugins: plugins.clone(),
                    strip_prefix,
                    strip_index: None,
                    static_mount: None,
                    timeout: None,
                    retry: None,
                });
                order_seq = order_seq.saturating_add(1);
            }
        }
    }

    let mut discovery_sources = Vec::new();
    if opts.auto_register_discovery {
        let ns_label = opts.namespace.as_deref().unwrap_or("all");
        discovery_sources.push(DiscoveryConfig::Kubernetes {
            id: format!("k8s-gateway-auto-{ns_label}"),
            enabled: true,
            namespace: opts.namespace.clone(),
            label_selector: None,
            api_server: opts.api_server.clone(),
            bearer_token: opts.bearer_token.clone(),
            ca_cert_path: opts.ca_cert_path.clone(),
            insecure_skip_tls_verify: opts.insecure_skip_tls_verify,
            refresh_interval_secs: 5,
        });
    }

    DynamicConfig::from_runtime(RuntimeConfig {
        routes,
        discovery_sources,
        ..RuntimeConfig::default()
    })
}

fn effective_namespace(ns: &str) -> &str {
    if ns.trim().is_empty() {
        "default"
    } else {
        ns.trim()
    }
}

fn index_target_gateways(
    gateways: &[GatewayResource],
    opts: &CompileOptions,
) -> HashMap<(String, String), MatchedGateway> {
    let mut index = HashMap::new();
    for gw in gateways {
        if gw.spec.gateway_class_name != opts.gateway_class_name {
            continue;
        }
        if let Some(target_name) = opts.gateway_name.as_deref()
            && gw.metadata.name != target_name
        {
            continue;
        }
        let ns = effective_namespace(&gw.metadata.namespace).to_string();
        let mut listener_hosts = HashMap::new();
        let mut all_hosts = Vec::new();
        let mut has_wildcard_listener = gw.spec.listeners.is_empty();

        for listener in &gw.spec.listeners {
            let host = listener
                .hostname
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
                .map(ToString::to_string);
            if let Some(ref h) = host {
                if !all_hosts.contains(h) {
                    all_hosts.push(h.clone());
                }
            } else {
                has_wildcard_listener = true;
            }
            if !listener.name.is_empty() {
                listener_hosts.insert(listener.name.clone(), host);
            }
        }

        index.insert(
            (ns, gw.metadata.name.clone()),
            MatchedGateway {
                listener_hosts,
                all_hosts,
                has_wildcard_listener,
            },
        );
    }
    index
}

/// 返回匹配到的 Gateway 域名约束集合；若没有任何 `parentRef` 命中目标 Gateway 则返回 `None`。
/// `Some(None)` 表示父 Gateway 存在通配 listener（不限制 Host）。
fn match_parent_gateways(
    hr: &HttpRouteResource,
    hr_ns: &str,
    gateways: &HashMap<(String, String), MatchedGateway>,
) -> Option<Option<Vec<String>>> {
    let mut matched_any = false;
    let mut wildcard = false;
    let mut collected = Vec::new();

    for parent in &hr.spec.parent_refs {
        let parent_ns = parent
            .namespace
            .as_deref()
            .map(effective_namespace)
            .unwrap_or(hr_ns);
        let Some(gw) = gateways.get(&(parent_ns.to_string(), parent.name.clone())) else {
            continue;
        };
        matched_any = true;
        if let Some(section) = parent.section_name.as_deref().filter(|s| !s.is_empty()) {
            match gw.listener_hosts.get(section) {
                Some(Some(h)) => {
                    if !collected.contains(h) {
                        collected.push(h.clone());
                    }
                }
                _ => wildcard = true,
            }
        } else if gw.has_wildcard_listener {
            wildcard = true;
        } else {
            for h in &gw.all_hosts {
                if !collected.contains(h) {
                    collected.push(h.clone());
                }
            }
        }
    }

    if !matched_any {
        return None;
    }
    if wildcard || collected.is_empty() {
        Some(None)
    } else {
        Some(Some(collected))
    }
}

fn resolve_effective_hosts(
    route_hosts: &[String],
    gateway_hosts: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    let cleaned_route: Vec<String> = route_hosts
        .iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty() && h != "*")
        .collect();

    match (cleaned_route.is_empty(), gateway_hosts) {
        (true, None) => None,
        (true, Some(gw)) => Some(gw.clone()),
        (false, None) => Some(cleaned_route),
        (false, Some(gw)) => {
            let gw_set: HashSet<&str> = gw.iter().map(String::as_str).collect();
            let intersected: Vec<String> = cleaned_route
                .into_iter()
                .filter(|h| {
                    gw_set.contains(h.as_str())
                        || gw
                            .iter()
                            .any(|pattern| galax_model::matches_wildcard_suffix(pattern, h))
                })
                .collect();
            if intersected.is_empty() {
                Some(gw.clone())
            } else {
                Some(intersected)
            }
        }
    }
}

/// 选择权重最高且非零的 `backendRef` 映射为 `lb://<ns>/<svc>[:<port>]`。
fn select_primary_backend_uri(route_ns: &str, backends: &[HttpBackendRef]) -> Option<String> {
    let chosen = backends
        .iter()
        .filter(|b| !b.name.trim().is_empty() && b.weight.unwrap_or(1) > 0)
        .max_by_key(|b| b.weight.unwrap_or(1))?;

    let ns = chosen
        .namespace
        .as_deref()
        .map(effective_namespace)
        .unwrap_or(route_ns);
    let svc = chosen.name.trim();
    match chosen.port {
        Some(port) if port > 0 => Some(format!("lb://{ns}/{svc}:{port}")),
        _ => Some(format!("lb://{ns}/{svc}")),
    }
}

/// 将 Gateway API `PathMatch` 翻译为 Galax 路由路径模式，并返回前缀段数（供 `ReplacePrefixMatch` 裁剪）。
fn compile_path_match(path: Option<&HttpPathMatch>) -> (String, usize) {
    let Some(path) = path else {
        return ("/**".to_string(), 0);
    };
    let raw = path.value.as_deref().unwrap_or("/").trim();
    let normalized = if raw.is_empty() || raw == "/" {
        "/".to_string()
    } else if raw.starts_with('/') {
        raw.trim_end_matches('/').to_string()
    } else {
        format!("/{}", raw.trim_end_matches('/'))
    };

    let segments = normalized.split('/').filter(|s| !s.is_empty()).count();

    let match_type = path.match_type.as_deref().unwrap_or("PathPrefix");
    if match_type.eq_ignore_ascii_case("Exact") {
        (normalized, segments)
    } else if normalized == "/" {
        ("/**".to_string(), 0)
    } else {
        (format!("{normalized}/**"), segments)
    }
}

fn compile_predicates(
    m: &HttpRouteMatch,
    hosts: &Option<Vec<String>>,
    path_pattern: String,
) -> Predicates {
    let method = m
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_ascii_uppercase()]);

    let header = compile_header_matches(&m.headers);
    let query = compile_query_matches(&m.query_params);

    Predicates {
        path: Some(vec![path_pattern]),
        method,
        header,
        host: hosts.clone(),
        query,
        expr: None,
    }
}

fn compile_header_matches(items: &[HttpHeaderMatch]) -> Option<HashMap<String, HeaderMatch>> {
    if items.is_empty() {
        return None;
    }
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let name = item.name.trim();
        if name.is_empty() {
            continue;
        }
        let matcher = build_value_matcher(item.match_type.as_deref(), &item.value);
        map.insert(name.to_string(), matcher);
    }
    (!map.is_empty()).then_some(map)
}

fn compile_query_matches(items: &[HttpQueryParamMatch]) -> Option<HashMap<String, HeaderMatch>> {
    if items.is_empty() {
        return None;
    }
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let name = item.name.trim();
        if name.is_empty() {
            continue;
        }
        let matcher = build_value_matcher(item.match_type.as_deref(), &item.value);
        map.insert(name.to_string(), matcher);
    }
    (!map.is_empty()).then_some(map)
}

fn build_value_matcher(match_type: Option<&str>, value: &str) -> HeaderMatch {
    if match_type.is_some_and(|t| t.eq_ignore_ascii_case("RegularExpression"))
        && let Ok(spec) = RegexSpec::new(value)
    {
        return HeaderMatch::Regex(spec);
    }
    HeaderMatch::Exact(value.to_string())
}

/// 将 `RequestHeaderModifier` / `ResponseHeaderModifier` / `RequestMirror` 翻译为 Galax 原生插件。
fn compile_filters_to_plugins(
    route_ns: &str,
    filters: &[HttpRouteFilter],
) -> Vec<PluginDefinition> {
    let mut plugins = Vec::new();
    let mut header_rules = Vec::new();
    for filter in filters {
        if filter
            .filter_type
            .eq_ignore_ascii_case("RequestHeaderModifier")
            && let Some(modifier) = &filter.request_header_modifier
        {
            push_header_rules(&mut header_rules, "request", modifier);
        } else if filter
            .filter_type
            .eq_ignore_ascii_case("ResponseHeaderModifier")
            && let Some(modifier) = &filter.response_header_modifier
        {
            push_header_rules(&mut header_rules, "response", modifier);
        } else if filter.filter_type.eq_ignore_ascii_case("RequestMirror")
            && let Some(mirror) = &filter.request_mirror
            && let Some(backend) = &mirror.backend_ref
            && !backend.name.trim().is_empty()
        {
            let target_ns = backend
                .namespace
                .as_deref()
                .map(effective_namespace)
                .unwrap_or(route_ns);
            let port = backend.port.unwrap_or(80);
            let target = format!(
                "http://{}.{target_ns}.svc.cluster.local:{port}",
                backend.name.trim()
            );
            let sample_rate = if let Some(frac) = &mirror.fraction {
                let denom = frac.denominator.unwrap_or(100).max(1);
                (f64::from(frac.numerator) / f64::from(denom)).clamp(0.0, 1.0)
            } else if let Some(pct) = mirror.percent {
                (f64::from(pct) / 100.0).clamp(0.0, 1.0)
            } else {
                1.0
            };
            plugins.push(PluginDefinition {
                name: "TrafficMirror".to_string(),
                args: Some(json!({
                    "target": target,
                    "sample_rate": sample_rate,
                })),
                order: 10,
            });
        }
    }
    if !header_rules.is_empty() {
        plugins.push(PluginDefinition {
            name: "Header".to_string(),
            args: Some(json!({ "rules": header_rules })),
            order: 0,
        });
    }
    plugins
}

fn push_header_rules(out: &mut Vec<serde_json::Value>, target: &str, modifier: &HttpHeaderFilter) {
    for pair in &modifier.set {
        if !pair.name.trim().is_empty() {
            out.push(json!({
                "action": "set",
                "target": target,
                "name": pair.name.trim(),
                "value": pair.value,
            }));
        }
    }
    for pair in &modifier.add {
        if !pair.name.trim().is_empty() {
            out.push(json!({
                "action": "add",
                "target": target,
                "name": pair.name.trim(),
                "value": pair.value,
            }));
        }
    }
    for name in &modifier.remove {
        if !name.trim().is_empty() {
            out.push(json!({
                "action": "remove",
                "target": target,
                "name": name.trim(),
            }));
        }
    }
}

/// 当过滤器配置了 `URLRewrite` + `ReplacePrefixMatch: "/"` 时，自动启用 `strip_prefix` 裁剪匹配前缀。
fn detect_replace_prefix_root(filters: &[HttpRouteFilter]) -> bool {
    filters.iter().any(|f| {
        f.filter_type.eq_ignore_ascii_case("URLRewrite")
            && f.url_rewrite.as_ref().is_some_and(|rw| {
                rw.path.as_ref().is_some_and(|p| {
                    p.modifier_type.eq_ignore_ascii_case("ReplacePrefixMatch")
                        && p.replace_prefix_match.as_deref() == Some("/")
                })
            })
    })
}
