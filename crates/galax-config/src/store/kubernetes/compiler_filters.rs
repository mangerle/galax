//! Kubernetes Gateway API `HTTPRouteFilter` 到 Galax 原生插件与路径重写规则的编译器。

use galax_model::PluginDefinition;
use serde_json::{Value, json};

use super::compiler::{effective_namespace, format_lb_backend_uri};
use super::model::{HttpHeaderFilter, HttpRouteFilter};
use super::reference_grant::{CrossNamespaceRef, REASON_REF_NOT_PERMITTED, ReferenceGrantIndex};

/// 过滤器编译产物：原生插件列表及可选的跨命名空间引用拒权信息。
pub(super) struct CompiledFiltersOutcome {
    pub(super) plugins: Vec<PluginDefinition>,
    pub(super) ref_not_permitted_msg: Option<String>,
}

/// 将 `RequestHeaderModifier` / `ResponseHeaderModifier` / `RequestMirror` 翻译为 Galax 原生插件。
pub(super) fn compile_filters_to_plugins(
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

fn push_header_rules(out: &mut Vec<Value>, target: &str, modifier: &HttpHeaderFilter) {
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
pub(super) fn detect_replace_prefix_root(filters: &[HttpRouteFilter]) -> bool {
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
