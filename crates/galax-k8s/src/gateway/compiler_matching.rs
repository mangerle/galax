//! Kubernetes Gateway API 路由匹配、后端选择与状态构建纯函数辅助模块。
//!
//! # 设计原理（Why）
//! 将父 Gateway 索引与 Listener 匹配、域名交集运算、跨命名空间 `ReferenceGrant` 后端筛选、
//! 路径/gRPC 路径/谓词翻译以及路由状态对象装配从主编译驱动中剥离，使 `compiler.rs` 聚焦于
//! 各 CRD 资源域的编译流水线编排。

use std::collections::{HashMap, HashSet};

use galax_model::{HeaderMatch, Predicates, RegexSpec, matches_wildcard_suffix};

use super::compiler::CompileOptions;
use super::model::{
    GatewayResource, GrpcMethodMatch, HttpBackendRef, HttpPathMatch, HttpRouteMatch, ObjectMeta,
    ParentReference,
};
use super::reference_grant::{CrossNamespaceRef, REASON_REF_NOT_PERMITTED, ReferenceGrantIndex};
use super::status::{RouteParentStatusUpdate, RouteResourceKind, RouteStatusUpdate};

/// 匹配到的目标 Gateway 索引条目。
pub(super) struct MatchedGateway {
    /// listener 级别域名列表（若某 listener 未限定 hostname 则为 None，表示通配）。
    pub(super) listener_hosts: HashMap<String, Option<String>>,
    /// listener 名称到实际监听端口的映射（供 `TLSRoute` 绑定真实端口，杜绝硬编码 8443）。
    pub(super) listener_ports: HashMap<String, u16>,
    pub(super) all_hosts: Vec<String>,
    pub(super) has_wildcard_listener: bool,
}

/// Gateway 与 Route 域名约束求交后的显式状态（非法状态不可表示）。
pub(super) enum EffectiveHosts {
    /// 不限制 Host（通配）。
    Wildcard,
    /// 仅允许命中集合内的域名。
    Restricted(Vec<String>),
    /// 双方域名无交集：按 Gateway API 规范该路由不得绑定。
    EmptyIntersection,
}

pub(super) struct ParentMatchOutcome {
    pub(super) gateway_hosts: Option<Option<Vec<String>>>,
    pub(super) matched_parents: Vec<(String, String, Option<String>)>,
    pub(super) matched_listeners: Vec<(String, String, String)>,
    pub(super) matched_listener_ports: Vec<u16>,
}

/// 路由状态构建参数对象（收敛多参列表，消除 `too_many_arguments` 抑制）。
pub(super) struct RouteStatusParams<'a> {
    pub(super) kind: RouteResourceKind,
    pub(super) route_ns: &'a str,
    pub(super) meta: &'a ObjectMeta,
    pub(super) parents: &'a [(String, String, Option<String>)],
    pub(super) accepted: bool,
    pub(super) accepted_reason: &'a str,
    pub(super) accepted_message: &'a str,
    pub(super) resolved_refs_ok: bool,
    pub(super) resolved_refs_reason: &'a str,
    pub(super) resolved_refs_message: &'a str,
}

pub(super) enum BackendSelectOutcome {
    Selected {
        uri: String,
        /// 同规则下存在其他被 `ReferenceGrant` 拒绝的后端时保留诊断文案，如实回写 `ResolvedRefs=False`。
        denied_msg: Option<String>,
    },
    RefNotPermitted(String),
    NoneValid,
}

pub(super) fn effective_namespace(ns: &str) -> &str {
    if ns.trim().is_empty() {
        "default"
    } else {
        ns.trim()
    }
}

/// 将 K8s Service 坐标格式化为 Galax EndpointSlice 服务发现 `lb://` URI。
pub(super) fn format_lb_backend_uri(
    namespace: &str,
    service_name: &str,
    port: Option<u16>,
) -> String {
    match port {
        Some(p) if p > 0 => format!("lb://{namespace}/{service_name}:{p}"),
        _ => format!("lb://{namespace}/{service_name}"),
    }
}

pub(super) fn index_target_gateways(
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
        let mut listener_ports = HashMap::new();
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
                if listener.port > 0 {
                    listener_ports.insert(listener.name.clone(), listener.port);
                }
            }
        }

        index.insert(
            (ns, gw.metadata.name.clone()),
            MatchedGateway {
                listener_hosts,
                listener_ports,
                all_hosts,
                has_wildcard_listener,
            },
        );
    }
    index
}

pub(super) fn match_parent_gateways_detailed(
    parent_refs: &[ParentReference],
    route_ns: &str,
    gateways: &HashMap<(String, String), MatchedGateway>,
) -> ParentMatchOutcome {
    let mut matched_any = false;
    let mut wildcard = false;
    let mut collected = Vec::new();
    let mut matched_parents = Vec::new();
    let mut matched_listeners = Vec::new();
    let mut matched_listener_ports = Vec::new();

    for parent in parent_refs {
        let parent_ns = parent
            .namespace
            .as_deref()
            .map(effective_namespace)
            .unwrap_or(route_ns);
        let Some(gw) = gateways.get(&(parent_ns.to_string(), parent.name.clone())) else {
            continue;
        };
        if let Some(section) = parent.section_name.as_deref().filter(|s| !s.is_empty()) {
            match gw.listener_hosts.get(section) {
                Some(Some(h)) => {
                    matched_any = true;
                    if !collected.contains(h) {
                        collected.push(h.clone());
                    }
                    matched_parents.push((
                        parent_ns.to_string(),
                        parent.name.clone(),
                        Some(section.to_string()),
                    ));
                    matched_listeners.push((
                        parent_ns.to_string(),
                        parent.name.clone(),
                        section.to_string(),
                    ));
                    if let Some(&port) = gw.listener_ports.get(section) {
                        matched_listener_ports.push(port);
                    }
                }
                Some(None) => {
                    matched_any = true;
                    wildcard = true;
                    matched_parents.push((
                        parent_ns.to_string(),
                        parent.name.clone(),
                        Some(section.to_string()),
                    ));
                    matched_listeners.push((
                        parent_ns.to_string(),
                        parent.name.clone(),
                        section.to_string(),
                    ));
                    if let Some(&port) = gw.listener_ports.get(section) {
                        matched_listener_ports.push(port);
                    }
                }
                None => continue,
            }
        } else {
            matched_any = true;
            matched_parents.push((parent_ns.to_string(), parent.name.clone(), None));
            for listener_name in gw.listener_hosts.keys() {
                matched_listeners.push((
                    parent_ns.to_string(),
                    parent.name.clone(),
                    listener_name.clone(),
                ));
                if let Some(&port) = gw.listener_ports.get(listener_name) {
                    matched_listener_ports.push(port);
                }
            }
            if gw.has_wildcard_listener {
                wildcard = true;
            } else {
                for h in &gw.all_hosts {
                    if !collected.contains(h) {
                        collected.push(h.clone());
                    }
                }
            }
        }
    }

    let gateway_hosts = if !matched_any {
        None
    } else if wildcard || collected.is_empty() {
        Some(None)
    } else {
        Some(Some(collected))
    };

    ParentMatchOutcome {
        gateway_hosts,
        matched_parents,
        matched_listeners,
        matched_listener_ports,
    }
}

pub(super) fn increment_attached_counts(
    listeners: &[(String, String, String)],
    counts: &mut HashMap<(String, String, String), i32>,
) {
    let mut dedup = HashSet::with_capacity(listeners.len());
    for key in listeners {
        if dedup.insert(key) {
            let entry = counts.entry(key.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
}

pub(super) fn build_route_status(params: RouteStatusParams<'_>) -> RouteStatusUpdate {
    RouteStatusUpdate {
        kind: params.kind,
        namespace: params.route_ns.to_string(),
        name: params.meta.name.clone(),
        observed_generation: params.meta.generation.unwrap_or(1),
        parents: params
            .parents
            .iter()
            .map(|(p_ns, p_name, sec)| RouteParentStatusUpdate {
                parent_namespace: p_ns.clone(),
                parent_name: p_name.clone(),
                section_name: sec.clone(),
                accepted: params.accepted,
                accepted_reason: params.accepted_reason.to_string(),
                accepted_message: params.accepted_message.to_string(),
                resolved_refs_ok: params.resolved_refs_ok,
                resolved_refs_reason: params.resolved_refs_reason.to_string(),
                resolved_refs_message: params.resolved_refs_message.to_string(),
            })
            .collect(),
    }
}

pub(super) fn select_primary_backend_uri_checked(
    from_kind: &str,
    route_ns: &str,
    route_name: &str,
    rule_idx: usize,
    backends: &[HttpBackendRef],
    grants: &ReferenceGrantIndex<'_>,
    scheme: &str,
) -> BackendSelectOutcome {
    let mut permitted_backends = Vec::new();
    let mut denied_msg: Option<String> = None;

    for b in backends {
        if b.name.trim().is_empty() || b.weight.unwrap_or(1) <= 0 {
            continue;
        }
        let target_ns = b
            .namespace
            .as_deref()
            .map(effective_namespace)
            .unwrap_or(route_ns);
        let to_group = b.group.as_deref().unwrap_or("");
        let to_kind = b.kind.as_deref().unwrap_or("Service");

        let ok = grants.is_permitted(&CrossNamespaceRef {
            from_group: "gateway.networking.k8s.io",
            from_kind,
            from_namespace: route_ns,
            to_group,
            to_kind,
            to_namespace: target_ns,
            to_name: b.name.trim(),
        });
        if ok {
            permitted_backends.push(b);
        } else {
            let msg = format!(
                "{from_kind} [{route_ns}/{route_name}] 第 {rule_idx} 条规则跨命名空间引用 {to_kind} [{target_ns}/{}] 缺少合法 ReferenceGrant ({REASON_REF_NOT_PERMITTED})",
                b.name.trim()
            );
            log::warn!("{msg}");
            denied_msg = Some(msg);
        }
    }

    let Some(chosen) = permitted_backends
        .iter()
        .copied()
        .max_by_key(|b| b.weight.unwrap_or(1))
    else {
        return match denied_msg {
            Some(msg) => BackendSelectOutcome::RefNotPermitted(msg),
            None => BackendSelectOutcome::NoneValid,
        };
    };

    let ns = chosen
        .namespace
        .as_deref()
        .map(effective_namespace)
        .unwrap_or(route_ns);
    let uri = match chosen.port {
        Some(p) if p > 0 => format!("{scheme}://{ns}/{}:{p}", chosen.name.trim()),
        _ => format!("{scheme}://{ns}/{}", chosen.name.trim()),
    };
    BackendSelectOutcome::Selected { uri, denied_msg }
}

pub(super) fn resolve_effective_hosts(
    route_hosts: &[String],
    gateway_hosts: &Option<Vec<String>>,
) -> EffectiveHosts {
    let cleaned_route: Vec<String> = route_hosts
        .iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty() && h != "*")
        .collect();

    match (cleaned_route.is_empty(), gateway_hosts) {
        (true, None) => EffectiveHosts::Wildcard,
        (true, Some(gw)) => EffectiveHosts::Restricted(gw.clone()),
        (false, None) => EffectiveHosts::Restricted(cleaned_route),
        (false, Some(gw)) => {
            let gw_set: HashSet<&str> = gw.iter().map(String::as_str).collect();
            let mut intersected = Vec::new();
            // 1. 保留被 Gateway 域名精确匹配或通配覆盖的 Route 域名
            for h in &cleaned_route {
                if (gw_set.contains(h.as_str())
                    || gw.iter().any(|pattern| matches_wildcard_suffix(pattern, h)))
                    && !intersected.contains(h)
                {
                    intersected.push(h.clone());
                }
            }
            // 2. 反向通配：当 Route 声明 *.example.com 而 Gateway 声明更精确的 api.example.com 时保留后者
            for g in gw {
                if cleaned_route
                    .iter()
                    .any(|pattern| matches_wildcard_suffix(pattern, g))
                    && !intersected.contains(g)
                {
                    intersected.push(g.clone());
                }
            }
            if intersected.is_empty() {
                EffectiveHosts::EmptyIntersection
            } else {
                EffectiveHosts::Restricted(intersected)
            }
        }
    }
}

pub(super) fn compile_grpc_path(method: Option<&GrpcMethodMatch>) -> String {
    let Some(m) = method else {
        return "/**".to_string();
    };
    let svc = m
        .service
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let meth = m.method.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (svc, meth) {
        (Some(s), Some(me)) => format!("/{s}/{me}"),
        (Some(s), None) => format!("/{s}/**"),
        _ => "/**".to_string(),
    }
}

/// 将 Gateway API `PathMatch` 翻译为 Galax 路由路径模式，并返回前缀段数（供 `ReplacePrefixMatch` 裁剪）。
pub(super) fn compile_path_match(path: Option<&HttpPathMatch>) -> (String, usize) {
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

pub(super) fn compile_predicates(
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

    let header = compile_kv_matches(
        m.headers
            .iter()
            .map(|h| (h.name.as_str(), h.match_type.as_deref(), h.value.as_str())),
    );
    let query = compile_kv_matches(
        m.query_params
            .iter()
            .map(|q| (q.name.as_str(), q.match_type.as_deref(), q.value.as_str())),
    );

    Predicates {
        path: Some(vec![path_pattern]),
        method,
        header,
        host: hosts.clone(),
        query,
        expr: None,
    }
}

pub(super) fn compile_kv_matches<'a>(
    items: impl ExactSizeIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
) -> Option<HashMap<String, HeaderMatch>> {
    if items.len() == 0 {
        return None;
    }
    let mut map = HashMap::with_capacity(items.len());
    for (raw_name, match_type, value) in items {
        let name = raw_name.trim();
        if name.is_empty() {
            continue;
        }
        let matcher = build_value_matcher(name, match_type, value);
        map.insert(name.to_string(), matcher);
    }
    (!map.is_empty()).then_some(map)
}

fn build_value_matcher(name: &str, match_type: Option<&str>, value: &str) -> HeaderMatch {
    if match_type.is_some_and(|t| t.eq_ignore_ascii_case("RegularExpression")) {
        match RegexSpec::new(value) {
            Ok(spec) => return HeaderMatch::Regex(spec),
            Err(err) => {
                log::warn!(
                    "Gateway API 匹配项 [{name}] 的正则表达式 [{value}] 编译失败，已降级为精确匹配: {err}"
                );
            }
        }
    }
    HeaderMatch::Exact(value.to_string())
}
