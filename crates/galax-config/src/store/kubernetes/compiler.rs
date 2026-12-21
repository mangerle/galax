//! Kubernetes Gateway API (`Gateway` + `HTTPRoute` / `GRPCRoute` / `TLSRoute`) 到 Galax [`DynamicConfig`] 的纯函数编译器。
//!
//! # 设计原理（Why）
//! 将 K8s CRD 翻译隔离为无网络 I/O 的纯函数，并按资源域拆分为独立编译阶段：
//! 1. 路由 ID 与排序完全确定性，相同 K8s 资源集合编译出的 [`DynamicConfig`] 严格相等，
//!    防止无实质变更时触发数据面路由树重建。
//! 2. 所有边界场景（Host 交集、PathPrefix/Exact、Header/Query 正则、过滤器转换、权重主上游选择）
//!    均可由纯单元测试全覆盖。

use std::collections::HashMap;

use galax_model::{
    DiscoveryConfig, DynamicConfig, L4Protocol, L4RouteDefinition, Predicates, RouteDefinition,
    RuntimeConfig, SecretString,
};

use super::compiler_filters::{compile_filters_to_plugins, detect_replace_prefix_root};
use super::compiler_matching::{
    BackendSelectOutcome, EffectiveHosts, MatchedGateway, RouteStatusParams, build_route_status,
    compile_grpc_path, compile_kv_matches, compile_path_match, compile_predicates,
    increment_attached_counts, index_target_gateways, match_parent_gateways_detailed,
    resolve_effective_hosts, select_primary_backend_uri_checked,
};
use super::model::{
    GatewayClassResource, GatewayResource, GrpcRouteMatch, GrpcRouteResource, HttpRouteMatch,
    HttpRouteResource, ReferenceGrantResource, SecretResource, TlsRouteResource,
};
use super::reference_grant::{REASON_REF_NOT_PERMITTED, ReferenceGrantIndex};
use super::status::{
    GALAX_CONTROLLER_NAME, GatewayApiStatusPlan, GatewayClassStatusUpdate, GatewayStatusUpdate,
    ListenerStatusUpdate, RouteResourceKind, RouteStatusUpdate,
};
use super::tls_compile::{ListenerTlsDiagnostic, compile_gateway_tls_resources};

pub(super) use super::compiler_matching::{effective_namespace, format_lb_backend_uri};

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

/// 多资源路由编译阶段共享的可变产出累积器。
struct RouteCompileAccum {
    routes: Vec<RouteDefinition>,
    l4_routes: Vec<L4RouteDefinition>,
    route_statuses: Vec<RouteStatusUpdate>,
    attached_counts: HashMap<(String, String, String), i32>,
    order_seq: i32,
}

impl RouteCompileAccum {
    fn new() -> Self {
        Self {
            routes: Vec::new(),
            l4_routes: Vec::new(),
            route_statuses: Vec::new(),
            attached_counts: HashMap::new(),
            order_seq: 0,
        }
    }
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

    // 2-4. 按确定性顺序依次编译 HTTPRoute、GRPCRoute、TLSRoute
    let mut accum = RouteCompileAccum::new();
    compile_http_routes(snap.httproutes, &matched_gateways, &grants, &mut accum);
    compile_grpc_routes(snap.grpcroutes, &matched_gateways, &grants, &mut accum);
    compile_tls_routes(snap.tlsroutes, &matched_gateways, &grants, &mut accum);

    // 5. 组装 GatewayClass / Gateway Status 回写计划与自动服务发现配置
    let gateway_class_statuses = build_gateway_class_statuses(snap.gateway_classes, opts);
    let gateway_statuses = build_gateway_statuses(
        &target_gateway_objs,
        &accum.attached_counts,
        &compiled_tls.diagnostics,
    );
    let discovery_sources = build_auto_discovery_sources(opts);

    CompiledGatewayApi {
        config: DynamicConfig::from_runtime(RuntimeConfig {
            routes: accum.routes,
            l4_routes: accum.l4_routes,
            domains: compiled_tls.domains,
            certificates: compiled_tls.certificates,
            discovery_sources,
            ..RuntimeConfig::default()
        }),
        status_plan: GatewayApiStatusPlan {
            gateway_classes: gateway_class_statuses,
            gateways: gateway_statuses,
            routes: accum.route_statuses,
        },
    }
}

/// 编译所有 `HTTPRoute` 资源并累积路由定义、Listener 挂载计数与状态回写条目。
fn compile_http_routes(
    httproutes: &[HttpRouteResource],
    matched_gateways: &HashMap<(String, String), MatchedGateway>,
    grants: &ReferenceGrantIndex<'_>,
    accum: &mut RouteCompileAccum,
) {
    let mut sorted_http: Vec<&HttpRouteResource> = httproutes.iter().collect();
    sorted_http.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });

    for hr in sorted_http {
        let hr_ns = effective_namespace(&hr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&hr.spec.parent_refs, hr_ns, matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };

        let effective_hosts = match resolve_effective_hosts(&hr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => None,
            EffectiveHosts::Restricted(hosts) => Some(hosts),
            EffectiveHosts::EmptyIntersection => {
                accum
                    .route_statuses
                    .push(build_route_status(RouteStatusParams {
                        kind: RouteResourceKind::Http,
                        route_ns: hr_ns,
                        meta: &hr.metadata,
                        parents: &match_res.matched_parents,
                        accepted: false,
                        accepted_reason: "NoMatchingListenerHostname",
                        accepted_message: "HTTPRoute 与父 Gateway Listener 域名交集为空",
                        resolved_refs_ok: true,
                        resolved_refs_reason: "ResolvedRefs",
                        resolved_refs_message: "未进入后端解析",
                    }));
                continue;
            }
        };

        let mut any_ref_not_permitted = false;
        let mut ref_error_msg = String::new();
        let mut produced_any_route = false;

        for (rule_idx, rule) in hr.spec.rules.iter().enumerate() {
            let (uri, partial_denied) = match select_primary_backend_uri_checked(
                "HTTPRoute",
                hr_ns,
                &hr.metadata.name,
                rule_idx,
                &rule.backend_refs,
                grants,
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

            let filter_outcome = compile_filters_to_plugins(
                hr_ns,
                &hr.metadata.name,
                rule_idx,
                &rule.filters,
                grants,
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
                accum.routes.push(RouteDefinition {
                    id: route_id,
                    uri: uri.clone(),
                    order: accum.order_seq,
                    predicates,
                    plugins: plugins.clone(),
                    strip_prefix,
                    strip_index: None,
                    static_mount: None,
                    timeout: None,
                    retry: None,
                });
                produced_any_route = true;
                accum.order_seq = accum.order_seq.saturating_add(1);
            }
        }

        if produced_any_route {
            increment_attached_counts(&match_res.matched_listeners, &mut accum.attached_counts);
        }
        accum
            .route_statuses
            .push(build_route_status(RouteStatusParams {
                kind: RouteResourceKind::Http,
                route_ns: hr_ns,
                meta: &hr.metadata,
                parents: &match_res.matched_parents,
                accepted: true,
                accepted_reason: "Accepted",
                accepted_message: "HTTPRoute 已被 Galax 接受",
                resolved_refs_ok: !any_ref_not_permitted,
                resolved_refs_reason: if any_ref_not_permitted {
                    REASON_REF_NOT_PERMITTED
                } else {
                    "ResolvedRefs"
                },
                resolved_refs_message: if any_ref_not_permitted {
                    &ref_error_msg
                } else {
                    "所有后端引用已解析"
                },
            }));
    }
}

/// 编译所有 `GRPCRoute` 资源（映射为 `POST /{service}/{method}`）。
fn compile_grpc_routes(
    grpcroutes: &[GrpcRouteResource],
    matched_gateways: &HashMap<(String, String), MatchedGateway>,
    grants: &ReferenceGrantIndex<'_>,
    accum: &mut RouteCompileAccum,
) {
    let mut sorted_grpc: Vec<&GrpcRouteResource> = grpcroutes.iter().collect();
    sorted_grpc.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });

    for gr in sorted_grpc {
        let gr_ns = effective_namespace(&gr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&gr.spec.parent_refs, gr_ns, matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };
        let effective_hosts = match resolve_effective_hosts(&gr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => None,
            EffectiveHosts::Restricted(hosts) => Some(hosts),
            EffectiveHosts::EmptyIntersection => {
                accum
                    .route_statuses
                    .push(build_route_status(RouteStatusParams {
                        kind: RouteResourceKind::Grpc,
                        route_ns: gr_ns,
                        meta: &gr.metadata,
                        parents: &match_res.matched_parents,
                        accepted: false,
                        accepted_reason: "NoMatchingListenerHostname",
                        accepted_message: "GRPCRoute 与父 Gateway Listener 域名交集为空",
                        resolved_refs_ok: true,
                        resolved_refs_reason: "ResolvedRefs",
                        resolved_refs_message: "未进入后端解析",
                    }));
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
                grants,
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

            let default_matches = [GrpcRouteMatch::default()];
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
                accum.routes.push(RouteDefinition {
                    id: format!(
                        "k8s-grpc-{gr_ns}-{}-r{rule_idx}-m{match_idx}",
                        gr.metadata.name
                    ),
                    uri: uri.clone(),
                    order: accum.order_seq,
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
                accum.order_seq = accum.order_seq.saturating_add(1);
            }
        }
        if produced_any {
            increment_attached_counts(&match_res.matched_listeners, &mut accum.attached_counts);
        }
        accum
            .route_statuses
            .push(build_route_status(RouteStatusParams {
                kind: RouteResourceKind::Grpc,
                route_ns: gr_ns,
                meta: &gr.metadata,
                parents: &match_res.matched_parents,
                accepted: true,
                accepted_reason: "Accepted",
                accepted_message: "GRPCRoute 已被 Galax 接受",
                resolved_refs_ok: !any_ref_not_permitted,
                resolved_refs_reason: if any_ref_not_permitted {
                    REASON_REF_NOT_PERMITTED
                } else {
                    "ResolvedRefs"
                },
                resolved_refs_message: if any_ref_not_permitted {
                    &ref_error_msg
                } else {
                    "所有后端引用已解析"
                },
            }));
    }
}

/// 编译所有 `TLSRoute` 资源（映射为原生 L4 不终结 TLS SNI 透传路由）。
fn compile_tls_routes(
    tlsroutes: &[TlsRouteResource],
    matched_gateways: &HashMap<(String, String), MatchedGateway>,
    grants: &ReferenceGrantIndex<'_>,
    accum: &mut RouteCompileAccum,
) {
    let mut sorted_tls: Vec<&TlsRouteResource> = tlsroutes.iter().collect();
    sorted_tls.sort_by(|a, b| {
        a.metadata
            .namespace
            .cmp(&b.metadata.namespace)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });

    for tr in sorted_tls {
        let tr_ns = effective_namespace(&tr.metadata.namespace);
        let match_res =
            match_parent_gateways_detailed(&tr.spec.parent_refs, tr_ns, matched_gateways);
        let Some(gateway_hosts) = match_res.gateway_hosts else {
            continue;
        };
        let effective_hosts = match resolve_effective_hosts(&tr.spec.hostnames, &gateway_hosts) {
            EffectiveHosts::Wildcard => Vec::new(),
            EffectiveHosts::Restricted(hosts) => hosts,
            EffectiveHosts::EmptyIntersection => {
                accum
                    .route_statuses
                    .push(build_route_status(RouteStatusParams {
                        kind: RouteResourceKind::Tls,
                        route_ns: tr_ns,
                        meta: &tr.metadata,
                        parents: &match_res.matched_parents,
                        accepted: false,
                        accepted_reason: "NoMatchingListenerHostname",
                        accepted_message: "TLSRoute 与父 Gateway Listener 域名交集为空",
                        resolved_refs_ok: true,
                        resolved_refs_reason: "ResolvedRefs",
                        resolved_refs_message: "未进入后端解析",
                    }));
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
            accum
                .route_statuses
                .push(build_route_status(RouteStatusParams {
                    kind: RouteResourceKind::Tls,
                    route_ns: tr_ns,
                    meta: &tr.metadata,
                    parents: &match_res.matched_parents,
                    accepted: false,
                    accepted_reason: "NoMatchingParent",
                    accepted_message: "TLSRoute 匹配的父 Gateway Listener 未声明有效监听端口",
                    resolved_refs_ok: true,
                    resolved_refs_reason: "ResolvedRefs",
                    resolved_refs_message: "未进入后端解析",
                }));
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
                grants,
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
                accum.l4_routes.push(L4RouteDefinition {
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
            increment_attached_counts(&match_res.matched_listeners, &mut accum.attached_counts);
        }
        accum
            .route_statuses
            .push(build_route_status(RouteStatusParams {
                kind: RouteResourceKind::Tls,
                route_ns: tr_ns,
                meta: &tr.metadata,
                parents: &match_res.matched_parents,
                accepted: true,
                accepted_reason: "Accepted",
                accepted_message: "TLSRoute 已被 Galax 接受",
                resolved_refs_ok: !any_ref_not_permitted,
                resolved_refs_reason: if any_ref_not_permitted {
                    REASON_REF_NOT_PERMITTED
                } else {
                    "ResolvedRefs"
                },
                resolved_refs_message: if any_ref_not_permitted {
                    &ref_error_msg
                } else {
                    "所有后端引用已解析"
                },
            }));
    }
}

fn build_gateway_class_statuses(
    gateway_classes: &[GatewayClassResource],
    opts: &CompileOptions,
) -> Vec<GatewayClassStatusUpdate> {
    gateway_classes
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
        .collect()
}

fn build_gateway_statuses(
    target_gateway_objs: &[GatewayResource],
    attached_counts: &HashMap<(String, String, String), i32>,
    listener_tls_diags: &HashMap<(String, String, String), ListenerTlsDiagnostic>,
) -> Vec<GatewayStatusUpdate> {
    target_gateway_objs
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
        .collect()
}

fn build_auto_discovery_sources(opts: &CompileOptions) -> Vec<DiscoveryConfig> {
    if !opts.auto_register_discovery {
        return Vec::new();
    }
    let ns_label = opts.namespace.as_deref().unwrap_or("all");
    vec![DiscoveryConfig::Kubernetes {
        id: format!("k8s-gateway-auto-{ns_label}"),
        enabled: true,
        namespace: opts.namespace.clone(),
        label_selector: None,
        api_server: opts.api_server.clone(),
        bearer_token: opts.bearer_token.clone(),
        ca_cert_path: opts.ca_cert_path.clone(),
        insecure_skip_tls_verify: opts.insecure_skip_tls_verify,
        refresh_interval_secs: 5,
    }]
}
