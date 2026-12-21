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
    DiscoveryConfig, DynamicConfig, HeaderMatch, L4Protocol, L4RouteDefinition, PluginDefinition,
    Predicates, RegexSpec, RouteDefinition, RuntimeConfig, SecretString,
};
use serde_json::json;

use super::model::{
    GatewayClassResource, GatewayResource, GrpcRouteResource, HttpBackendRef, HttpHeaderFilter,
    HttpPathMatch, HttpRouteFilter, HttpRouteMatch, HttpRouteResource, ParentReference,
    ReferenceGrantResource, SecretResource, TlsRouteResource,
};
use super::reference_grant::{CrossNamespaceRef, REASON_REF_NOT_PERMITTED, ReferenceGrantIndex};
use super::status::{
    GALAX_CONTROLLER_NAME, GatewayApiStatusPlan, GatewayClassStatusUpdate, GatewayStatusUpdate,
    ListenerStatusUpdate, RouteParentStatusUpdate, RouteResourceKind, RouteStatusUpdate,
};
use super::tls_compile::compile_gateway_tls_resources;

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
    /// listener 名称到实际监听端口的映射（供 `TLSRoute` 绑定真实端口，杜绝硬编码 8443）。
    listener_ports: HashMap<String, u16>,
    all_hosts: Vec<String>,
    has_wildcard_listener: bool,
}

/// Gateway 与 HTTPRoute 域名约束求交后的显式状态（非法状态不可表示）。
enum EffectiveHosts {
    /// 不限制 Host（通配）。
    Wildcard,
    /// 仅允许命中集合内的域名。
    Restricted(Vec<String>),
    /// 双方域名无交集：按 Gateway API 规范该 HTTPRoute 不得绑定。
    EmptyIntersection,
}

/// 全量 Kubernetes Gateway API 资源快照（纯函数编译输入）。
#[derive(Default)]
pub(super) struct GatewayApiSnapshot<'a> {
    pub gateway_classes: &'a [GatewayClassResource],
    pub gateways: &'a [GatewayResource],
    pub httproutes: &'a [HttpRouteResource],
    pub grpcroutes: &'a [GrpcRouteResource],
    pub tlsroutes: &'a [TlsRouteResource],
    pub reference_grants: &'a [ReferenceGrantResource],
    pub secrets: &'a [SecretResource],
}

/// Gateway API 编译输出：数据面 [`DynamicConfig`] + 控制面 [`GatewayApiStatusPlan`]。
pub(super) struct CompiledGatewayApi {
    pub config: DynamicConfig,
    pub status_plan: GatewayApiStatusPlan,
}

/// 将 K8s `Gateway` 与 `HTTPRoute` 列表编译为标准 Galax [`DynamicConfig`]（保留兼容入口）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn compile_gateway_api_to_config(
    gateways: &[GatewayResource],
    httproutes: &[HttpRouteResource],
    opts: &CompileOptions,
) -> DynamicConfig {
    compile_gateway_api_snapshot(
        &GatewayApiSnapshot {
            gateways,
            httproutes,
            ..GatewayApiSnapshot::default()
        },
        opts,
    )
    .config
}

/// 将完整 Gateway API 资源快照编译为 [`DynamicConfig`] 及待回写的 [`GatewayApiStatusPlan`]。
pub(super) fn compile_gateway_api_snapshot(
    snap: &GatewayApiSnapshot<'_>,
    opts: &CompileOptions,
) -> CompiledGatewayApi {
    let grants = ReferenceGrantIndex::new(snap.reference_grants);
    let matched_gateways = index_target_gateways(snap.gateways, opts);
    let target_gateway_objs: Vec<GatewayResource> = snap
        .gateways
        .iter()
        .filter(|gw| {
            let ns = effective_namespace(&gw.metadata.namespace);
            matched_gateways.contains_key(&(ns.to_string(), gw.metadata.name.clone()))
        })
        .cloned()
        .collect();

    // 1. 编译 Gateway Listener TLS Secret（强制校验跨命名空间 ReferenceGrant）
    let compiled_tls = compile_gateway_tls_resources(&target_gateway_objs, snap.secrets, &grants);
    let certificates = compiled_tls.certificates;
    let domains = compiled_tls.domains;
    let listener_tls_diags = compiled_tls.diagnostics;

    let mut routes = Vec::new();
    let mut l4_routes = Vec::new();
    let mut route_statuses = Vec::new();
    let mut attached_counts: HashMap<(String, String, String), i32> = HashMap::new();
    let mut order_seq = 0i32;

    // 2. 编译 HTTPRoute（确定性排序）
    let mut sorted_http: Vec<&HttpRouteResource> = snap.httproutes.iter().collect();
    sorted_http.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });

    for hr in sorted_http {
        let hr_ns = effective_namespace(&hr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&hr.spec.parent_refs, hr_ns, &matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };

        let effective_hosts = match resolve_effective_hosts(&hr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => None,
            EffectiveHosts::Restricted(hosts) => Some(hosts),
            EffectiveHosts::EmptyIntersection => {
                route_statuses.push(build_route_status(
                    RouteResourceKind::Http,
                    hr_ns,
                    &hr.metadata,
                    &match_res.matched_parents,
                    false,
                    "NoMatchingListenerHostname",
                    "HTTPRoute 与父 Gateway Listener 域名交集为空",
                    true,
                    "ResolvedRefs",
                    "未进入后端解析",
                ));
                continue;
            }
        };

        let mut any_ref_not_permitted = false;
        let mut ref_error_msg = String::new();
        let mut produced_any_route = false;

        for (rule_idx, rule) in hr.spec.rules.iter().enumerate() {
            let backend_outcome = select_primary_backend_uri_checked(
                "HTTPRoute",
                hr_ns,
                &hr.metadata.name,
                rule_idx,
                &rule.backend_refs,
                &grants,
                "lb",
            );
            let (uri, partial_denied) = match backend_outcome {
                BackendSelectOutcome::Selected { uri, denied_msg } => (uri, denied_msg),
                BackendSelectOutcome::RefNotPermitted(msg) => {
                    any_ref_not_permitted = true;
                    ref_error_msg = msg;
                    continue;
                }
                BackendSelectOutcome::NoneValid => continue,
            };
            if let Some(msg) = partial_denied {
                any_ref_not_permitted = true;
                ref_error_msg = msg;
            }

            let filter_outcome = compile_filters_to_plugins(
                hr_ns,
                &hr.metadata.name,
                rule_idx,
                &rule.filters,
                &grants,
            );
            if let Some(msg) = filter_outcome.ref_not_permitted_msg {
                any_ref_not_permitted = true;
                ref_error_msg = msg;
            }
            let plugins = filter_outcome.plugins;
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
                produced_any_route = true;
                order_seq = order_seq.saturating_add(1);
            }
        }

        if produced_any_route {
            increment_attached_counts(&match_res.matched_listeners, &mut attached_counts);
        }
        route_statuses.push(build_route_status(
            RouteResourceKind::Http,
            hr_ns,
            &hr.metadata,
            &match_res.matched_parents,
            true,
            "Accepted",
            "HTTPRoute 已被 Galax 接受",
            !any_ref_not_permitted,
            if any_ref_not_permitted {
                REASON_REF_NOT_PERMITTED
            } else {
                "ResolvedRefs"
            },
            if any_ref_not_permitted {
                &ref_error_msg
            } else {
                "所有后端引用已解析"
            },
        ));
    }

    // 3. 编译 GRPCRoute（映射为 POST /{service}/{method}）
    let mut sorted_grpc: Vec<&GrpcRouteResource> = snap.grpcroutes.iter().collect();
    sorted_grpc.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });
    for gr in sorted_grpc {
        let gr_ns = effective_namespace(&gr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&gr.spec.parent_refs, gr_ns, &matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };
        let effective_hosts = match resolve_effective_hosts(&gr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => None,
            EffectiveHosts::Restricted(hosts) => Some(hosts),
            EffectiveHosts::EmptyIntersection => {
                route_statuses.push(build_route_status(
                    RouteResourceKind::Grpc,
                    gr_ns,
                    &gr.metadata,
                    &match_res.matched_parents,
                    false,
                    "NoMatchingListenerHostname",
                    "GRPCRoute 与父 Gateway Listener 域名交集为空",
                    true,
                    "ResolvedRefs",
                    "未进入后端解析",
                ));
                continue;
            }
        };

        let mut any_ref_not_permitted = false;
        let mut ref_error_msg = String::new();
        let mut produced_any = false;
        for (rule_idx, rule) in gr.spec.rules.iter().enumerate() {
            let (uri, partial_denied) = match select_primary_backend_uri_checked(
                "GRPCRoute",
                gr_ns,
                &gr.metadata.name,
                rule_idx,
                &rule.backend_refs,
                &grants,
                "lb",
            ) {
                BackendSelectOutcome::Selected { uri, denied_msg } => (uri, denied_msg),
                BackendSelectOutcome::RefNotPermitted(msg) => {
                    any_ref_not_permitted = true;
                    ref_error_msg = msg;
                    continue;
                }
                BackendSelectOutcome::NoneValid => continue,
            };
            if let Some(msg) = partial_denied {
                any_ref_not_permitted = true;
                ref_error_msg = msg;
            }

            let default_matches = [super::model::GrpcRouteMatch::default()];
            let matches = if rule.matches.is_empty() {
                &default_matches[..]
            } else {
                &rule.matches[..]
            };
            for (match_idx, m) in matches.iter().enumerate() {
                let path_pattern = compile_grpc_path(m.method.as_ref());
                let header = compile_kv_matches(
                    m.headers
                        .iter()
                        .map(|h| (h.name.as_str(), h.match_type.as_deref(), h.value.as_str())),
                );
                routes.push(RouteDefinition {
                    id: format!(
                        "k8s-grpc-{gr_ns}-{}-r{rule_idx}-m{match_idx}",
                        gr.metadata.name
                    ),
                    uri: uri.clone(),
                    order: order_seq,
                    predicates: Predicates {
                        path: Some(vec![path_pattern]),
                        method: Some(vec!["POST".to_string()]),
                        header,
                        query: None,
                        host: effective_hosts.clone(),
                        expr: None,
                    },
                    plugins: Vec::new(),
                    strip_prefix: None,
                    strip_index: None,
                    static_mount: None,
                    timeout: None,
                    retry: None,
                });
                produced_any = true;
                order_seq = order_seq.saturating_add(1);
            }
        }
        if produced_any {
            increment_attached_counts(&match_res.matched_listeners, &mut attached_counts);
        }
        route_statuses.push(build_route_status(
            RouteResourceKind::Grpc,
            gr_ns,
            &gr.metadata,
            &match_res.matched_parents,
            true,
            "Accepted",
            "GRPCRoute 已被 Galax 接受",
            !any_ref_not_permitted,
            if any_ref_not_permitted {
                REASON_REF_NOT_PERMITTED
            } else {
                "ResolvedRefs"
            },
            if any_ref_not_permitted {
                &ref_error_msg
            } else {
                "所有后端引用已解析"
            },
        ));
    }

    // 4. 编译 TLSRoute（升级为原生 L4 不终结 TLS SNI 透传路由）
    let mut sorted_tls: Vec<&TlsRouteResource> = snap.tlsroutes.iter().collect();
    sorted_tls.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });
    for tr in sorted_tls {
        let tr_ns = effective_namespace(&tr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&tr.spec.parent_refs, tr_ns, &matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };
        let effective_hosts = match resolve_effective_hosts(&tr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => Vec::new(),
            EffectiveHosts::Restricted(hosts) => hosts,
            EffectiveHosts::EmptyIntersection => {
                route_statuses.push(build_route_status(
                    RouteResourceKind::Tls,
                    tr_ns,
                    &tr.metadata,
                    &match_res.matched_parents,
                    false,
                    "NoMatchingListenerHostname",
                    "TLSRoute 与父 Gateway Listener 域名交集为空",
                    true,
                    "ResolvedRefs",
                    "未进入后端解析",
                ));
                continue;
            }
        };

        // 从匹配的父 Gateway Listener 提取真实监听端口（去重），消除硬编码 8443。
        let mut listen_ports: Vec<u16> = match_res
            .matched_listener_ports
            .iter()
            .copied()
            .filter(|&p| p > 0)
            .collect();
        listen_ports.sort_unstable();
        listen_ports.dedup();
        if listen_ports.is_empty() {
            route_statuses.push(build_route_status(
                RouteResourceKind::Tls,
                tr_ns,
                &tr.metadata,
                &match_res.matched_parents,
                false,
                "NoMatchingParent",
                "TLSRoute 匹配的父 Gateway Listener 未声明有效监听端口",
                true,
                "ResolvedRefs",
                "未进入后端解析",
            ));
            continue;
        }

        let mut any_ref_not_permitted = false;
        let mut ref_error_msg = String::new();
        let mut produced_any = false;
        for (rule_idx, rule) in tr.spec.rules.iter().enumerate() {
            let (uri, partial_denied) = match select_primary_backend_uri_checked(
                "TLSRoute",
                tr_ns,
                &tr.metadata.name,
                rule_idx,
                &rule.backend_refs,
                &grants,
                "lb",
            ) {
                BackendSelectOutcome::Selected { uri, denied_msg } => (uri, denied_msg),
                BackendSelectOutcome::RefNotPermitted(msg) => {
                    any_ref_not_permitted = true;
                    ref_error_msg = msg;
                    continue;
                }
                BackendSelectOutcome::NoneValid => continue,
            };
            if let Some(msg) = partial_denied {
                any_ref_not_permitted = true;
                ref_error_msg = msg;
            }
            for &listen_port in &listen_ports {
                let id = if listen_ports.len() == 1 {
                    format!("k8s-tls-{tr_ns}-{}-r{rule_idx}", tr.metadata.name)
                } else {
                    format!(
                        "k8s-tls-{tr_ns}-{}-r{rule_idx}-p{listen_port}",
                        tr.metadata.name
                    )
                };
                l4_routes.push(L4RouteDefinition {
                    id,
                    listen_port,
                    protocol: L4Protocol::TlsPassthrough,
                    sni_hosts: effective_hosts.clone(),
                    upstream: uri.clone(),
                    idle_timeout_secs: None,
                });
            }
            produced_any = true;
        }
        if produced_any {
            increment_attached_counts(&match_res.matched_listeners, &mut attached_counts);
        }
        route_statuses.push(build_route_status(
            RouteResourceKind::Tls,
            tr_ns,
            &tr.metadata,
            &match_res.matched_parents,
            true,
            "Accepted",
            "TLSRoute 已被 Galax 接受",
            !any_ref_not_permitted,
            if any_ref_not_permitted {
                REASON_REF_NOT_PERMITTED
            } else {
                "ResolvedRefs"
            },
            if any_ref_not_permitted {
                &ref_error_msg
            } else {
                "所有后端引用已解析"
            },
        ));
    }

    // 5. 组装 GatewayClass 与 Gateway Status 回写计划
    let gateway_class_statuses: Vec<GatewayClassStatusUpdate> = snap
        .gateway_classes
        .iter()
        .filter(|gc| {
            gc.metadata.name == opts.gateway_class_name
                || gc.spec.controller_name == GALAX_CONTROLLER_NAME
        })
        .map(|gc| GatewayClassStatusUpdate {
            name: gc.metadata.name.clone(),
            observed_generation: gc.metadata.generation.unwrap_or(1),
            accepted: true,
            reason: "Accepted".to_string(),
            message: "GatewayClass 已被 Galax 控制器接受".to_string(),
        })
        .collect();

    let gateway_statuses: Vec<GatewayStatusUpdate> = target_gateway_objs
        .iter()
        .map(|gw| {
            let gw_ns = effective_namespace(&gw.metadata.namespace).to_string();
            let listeners = gw
                .spec
                .listeners
                .iter()
                .map(|l| {
                    let key = (gw_ns.clone(), gw.metadata.name.clone(), l.name.clone());
                    let attached = attached_counts.get(&key).copied().unwrap_or(0);
                    let diag = listener_tls_diags.get(&key);
                    ListenerStatusUpdate {
                        name: l.name.clone(),
                        attached_routes: attached,
                        resolved_refs_ok: diag.map(|d| d.resolved_refs_ok).unwrap_or(true),
                        resolved_refs_reason: diag
                            .map(|d| d.reason.to_string())
                            .unwrap_or_else(|| "ResolvedRefs".to_string()),
                        resolved_refs_message: diag
                            .map(|d| d.message.clone())
                            .unwrap_or_else(|| "Listener 引用解析成功".to_string()),
                    }
                })
                .collect();
            GatewayStatusUpdate {
                namespace: gw_ns,
                name: gw.metadata.name.clone(),
                observed_generation: gw.metadata.generation.unwrap_or(1),
                accepted: true,
                programmed: true,
                listeners,
            }
        })
        .collect();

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

    CompiledGatewayApi {
        config: DynamicConfig::from_runtime(RuntimeConfig {
            routes,
            l4_routes,
            domains,
            certificates,
            discovery_sources,
            ..RuntimeConfig::default()
        }),
        status_plan: GatewayApiStatusPlan {
            gateway_classes: gateway_class_statuses,
            gateways: gateway_statuses,
            routes: route_statuses,
        },
    }
}

struct ParentMatchOutcome {
    gateway_hosts: Option<Option<Vec<String>>>,
    matched_parents: Vec<(String, String, Option<String>)>,
    matched_listeners: Vec<(String, String, String)>,
    matched_listener_ports: Vec<u16>,
}

fn match_parent_gateways_detailed(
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

fn increment_attached_counts(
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

#[allow(clippy::too_many_arguments)]
fn build_route_status(
    kind: RouteResourceKind,
    route_ns: &str,
    meta: &super::model::ObjectMeta,
    parents: &[(String, String, Option<String>)],
    accepted: bool,
    accepted_reason: &str,
    accepted_message: &str,
    resolved_refs_ok: bool,
    resolved_refs_reason: &str,
    resolved_refs_message: &str,
) -> RouteStatusUpdate {
    RouteStatusUpdate {
        kind,
        namespace: route_ns.to_string(),
        name: meta.name.clone(),
        observed_generation: meta.generation.unwrap_or(1),
        parents: parents
            .iter()
            .map(|(p_ns, p_name, sec)| RouteParentStatusUpdate {
                parent_namespace: p_ns.clone(),
                parent_name: p_name.clone(),
                section_name: sec.clone(),
                accepted,
                accepted_reason: accepted_reason.to_string(),
                accepted_message: accepted_message.to_string(),
                resolved_refs_ok,
                resolved_refs_reason: resolved_refs_reason.to_string(),
                resolved_refs_message: resolved_refs_message.to_string(),
            })
            .collect(),
    }
}

enum BackendSelectOutcome {
    Selected {
        uri: String,
        /// 同规则下存在其他被 `ReferenceGrant` 拒绝的后端时保留诊断文案，如实回写 `ResolvedRefs=False`。
        denied_msg: Option<String>,
    },
    RefNotPermitted(String),
    NoneValid,
}

fn select_primary_backend_uri_checked(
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

fn compile_grpc_path(method: Option<&super::model::GrpcMethodMatch>) -> String {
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

fn resolve_effective_hosts(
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
                    || gw
                        .iter()
                        .any(|pattern| galax_model::matches_wildcard_suffix(pattern, h)))
                    && !intersected.contains(h)
                {
                    intersected.push(h.clone());
                }
            }
            // 2. 反向通配：当 Route 声明 *.example.com 而 Gateway 声明更精确的 api.example.com 时保留后者
            for g in gw {
                if cleaned_route
                    .iter()
                    .any(|pattern| galax_model::matches_wildcard_suffix(pattern, g))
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

/// 将 K8s Service 坐标格式化为 Galax EndpointSlice 服务发现 `lb://` URI。
fn format_lb_backend_uri(namespace: &str, service_name: &str, port: Option<u16>) -> String {
    match port {
        Some(p) if p > 0 => format!("lb://{namespace}/{service_name}:{p}"),
        _ => format!("lb://{namespace}/{service_name}"),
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

fn compile_kv_matches<'a>(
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

/// 将 `RequestHeaderModifier` / `ResponseHeaderModifier` / `RequestMirror` 翻译为 Galax 原生插件。
struct CompiledFiltersOutcome {
    plugins: Vec<PluginDefinition>,
    ref_not_permitted_msg: Option<String>,
}

fn compile_filters_to_plugins(
    route_ns: &str,
    route_name: &str,
    rule_idx: usize,
    filters: &[HttpRouteFilter],
    grants: &ReferenceGrantIndex<'_>,
) -> CompiledFiltersOutcome {
    let mut plugins = Vec::new();
    let mut header_rules = Vec::new();
    let mut ref_not_permitted_msg = None;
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
            let to_group = backend.group.as_deref().unwrap_or("");
            let to_kind = backend.kind.as_deref().unwrap_or("Service");
            // 强制与主后端一致的跨命名空间 ReferenceGrant 校验，杜绝越权流量镜像。
            if !grants.is_permitted(&CrossNamespaceRef {
                from_group: "gateway.networking.k8s.io",
                from_kind: "HTTPRoute",
                from_namespace: route_ns,
                to_group,
                to_kind,
                to_namespace: target_ns,
                to_name: backend.name.trim(),
            }) {
                let msg = format!(
                    "HTTPRoute [{route_ns}/{route_name}] 第 {rule_idx} 条规则的 RequestMirror 跨命名空间引用 {to_kind} [{target_ns}/{}] 缺少合法 ReferenceGrant ({REASON_REF_NOT_PERMITTED})",
                    backend.name.trim()
                );
                log::warn!("{msg}");
                ref_not_permitted_msg = Some(msg);
                continue;
            }
            let target = format_lb_backend_uri(target_ns, backend.name.trim(), backend.port);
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
    CompiledFiltersOutcome {
        plugins,
        ref_not_permitted_msg,
    }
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
