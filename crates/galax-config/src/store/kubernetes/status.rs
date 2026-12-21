//! Kubernetes Gateway API Status 条件级 diff 与有限并发回写控制器。
//!
//! # 设计原理（Why）
//! - Gateway API Conformance 要求控制器向 `GatewayClass`、`Gateway`、`HTTPRoute` 等资源的
//!   `/status` 子资源回写 `Accepted`、`Programmed`、`ResolvedRefs` 及 `attachedRoutes`；
//! - 每次回写前必须先 `GET` 远端现有状态并保留他方控制器条目；非 404 错误严禁静默降级为“空状态”，
//!   防止 API Server 偶发超时时误抹除集群中其他控制器的 `status.parents`；
//! - 采用有界并发（`STATUS_RECONCILE_CONCURRENCY`）批量回写，并在独立后台协程中运行，
//!   既避免数百条 Route 串行回写耗时过长，又绝不阻塞 Lease 续约或主 Watch 变更下发。

use futures::stream::{self, StreamExt};
use galax_k8s_client::K8sHttpClient;
use serde_json::{Value, json};

use super::lease::format_rfc3339_utc_now;

/// Galax Gateway API 默认控制器标识。
pub(super) const GALAX_CONTROLLER_NAME: &str = "galax.io/gateway-controller";
/// Status 回写有界并发度（平衡 API Server 压力与百级 Route 吞吐）。
const STATUS_RECONCILE_CONCURRENCY: usize = 8;

/// 编译阶段产出的全量 Status 回写计划。
#[derive(Debug, Clone, Default)]
pub(super) struct GatewayApiStatusPlan {
    pub gateway_classes: Vec<GatewayClassStatusUpdate>,
    pub gateways: Vec<GatewayStatusUpdate>,
    pub routes: Vec<RouteStatusUpdate>,
}

#[derive(Debug, Clone)]
pub(super) struct GatewayClassStatusUpdate {
    pub name: String,
    pub observed_generation: i64,
    pub accepted: bool,
    pub reason: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub(super) struct ListenerStatusUpdate {
    pub name: String,
    pub attached_routes: i32,
    pub resolved_refs_ok: bool,
    pub resolved_refs_reason: String,
    pub resolved_refs_message: String,
}

#[derive(Debug, Clone)]
pub(super) struct GatewayStatusUpdate {
    pub namespace: String,
    pub name: String,
    pub observed_generation: i64,
    pub accepted: bool,
    pub programmed: bool,
    pub listeners: Vec<ListenerStatusUpdate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteResourceKind {
    Http,
    Grpc,
    Tls,
}

impl RouteResourceKind {
    fn api_version_plural(self) -> (&'static str, &'static str) {
        match self {
            Self::Http => ("v1", "httproutes"),
            Self::Grpc => ("v1", "grpcroutes"),
            Self::Tls => ("v1alpha2", "tlsroutes"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct RouteParentStatusUpdate {
    pub parent_namespace: String,
    pub parent_name: String,
    pub section_name: Option<String>,
    pub accepted: bool,
    pub accepted_reason: String,
    pub accepted_message: String,
    pub resolved_refs_ok: bool,
    pub resolved_refs_reason: String,
    pub resolved_refs_message: String,
}

#[derive(Debug, Clone)]
pub(super) struct RouteStatusUpdate {
    pub kind: RouteResourceKind,
    pub namespace: String,
    pub name: String,
    pub observed_generation: i64,
    pub parents: Vec<RouteParentStatusUpdate>,
}

/// 将编译阶段产出的 Status 计划通过条件级 diff 后按需有限并发回写至 Kubernetes API Server。
///
/// # 设计原理（Why）
/// - 遵循 K8s API 约定：仅当 condition 的 `status` 实际翻转时才更新 `lastTransitionTime`；
/// - 若目标 status 与 API Server 当前值完全一致，则跳过 `PATCH`，避免周期性对账引发写入风暴；
/// - `GET` 遇到非 404 异常（如网络超时或 5xx）时直接跳过本资源，严禁把未知远端状态当作空切片覆盖写回。
pub(super) async fn reconcile_gateway_api_status(k8s: &K8sHttpClient, plan: &GatewayApiStatusPlan) {
    let base = k8s.base_url();
    let now = format_rfc3339_utc_now();

    stream::iter(&plan.gateway_classes)
        .for_each_concurrent(STATUS_RECONCILE_CONCURRENCY, |gc| {
            let now = now.as_str();
            async move {
                reconcile_one_gateway_class(k8s, base, gc, now).await;
            }
        })
        .await;

    stream::iter(&plan.gateways)
        .for_each_concurrent(STATUS_RECONCILE_CONCURRENCY, |gw| {
            let now = now.as_str();
            async move {
                reconcile_one_gateway(k8s, base, gw, now).await;
            }
        })
        .await;

    stream::iter(&plan.routes)
        .for_each_concurrent(STATUS_RECONCILE_CONCURRENCY, |route| {
            let now = now.as_str();
            async move {
                reconcile_one_route(k8s, base, route, now).await;
            }
        })
        .await;
}

async fn reconcile_one_gateway_class(
    k8s: &K8sHttpClient,
    base: &str,
    gc: &GatewayClassStatusUpdate,
    now: &str,
) {
    let url = format!(
        "{base}/apis/gateway.networking.k8s.io/v1/gatewayclasses/{}/status",
        gc.name
    );
    let existing_doc = match k8s.get_json_opt::<Value>(&url, "GatewayClass Status").await {
        Ok(doc) => doc,
        Err(err) => {
            log::warn!(
                "读取 GatewayClass [{}] 现有 Status 失败，跳过本轮回写以避免覆盖: {err}",
                gc.name
            );
            return;
        }
    };
    let existing_conds = existing_doc.as_ref().and_then(|v| {
        v.pointer("/status/conditions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    });
    let desired = vec![condition_json(
        "Accepted",
        gc.accepted,
        gc.observed_generation,
        now,
        &gc.reason,
        &gc.message,
    )];
    let (merged, changed) = merge_conditions_with_diff(existing_conds, desired, now);
    if !changed {
        return;
    }
    let payload = json!({ "status": { "conditions": merged } });
    if let Err(err) = k8s
        .patch_merge_json::<Value, Value>(&url, &payload, "GatewayClass Status")
        .await
    {
        log::warn!("回写 GatewayClass [{}] Status 失败: {err}", gc.name);
    }
}

async fn reconcile_one_gateway(
    k8s: &K8sHttpClient,
    base: &str,
    gw: &GatewayStatusUpdate,
    now: &str,
) {
    let url = format!(
        "{base}/apis/gateway.networking.k8s.io/v1/namespaces/{}/gateways/{}/status",
        gw.namespace, gw.name
    );
    let existing_doc = match k8s.get_json_opt::<Value>(&url, "Gateway Status").await {
        Ok(doc) => doc,
        Err(err) => {
            log::warn!(
                "读取 Gateway [{}/{}] 现有 Status 失败，跳过本轮回写以避免覆盖: {err}",
                gw.namespace,
                gw.name
            );
            return;
        }
    };
    let existing_status = existing_doc.as_ref().and_then(|v| v.get("status"));
    let Some(payload) = build_gateway_status_patch(existing_status, gw, now) else {
        return;
    };
    if let Err(err) = k8s
        .patch_merge_json::<Value, Value>(&url, &payload, "Gateway Status")
        .await
    {
        log::warn!(
            "回写 Gateway [{}/{}] Status 失败: {err}",
            gw.namespace,
            gw.name
        );
    }
}

async fn reconcile_one_route(
    k8s: &K8sHttpClient,
    base: &str,
    route: &RouteStatusUpdate,
    now: &str,
) {
    let (ver, plural) = route.kind.api_version_plural();
    let url = format!(
        "{base}/apis/gateway.networking.k8s.io/{ver}/namespaces/{}/{plural}/{}/status",
        route.namespace, route.name
    );
    // 先读取现有 status.parents，保留其他控制器写入的条目；GET 非 404 错误严禁降级为空切片覆盖写回。
    let existing_doc = match k8s
        .get_json_opt::<Value>(&url, "Gateway API Route Status")
        .await
    {
        Ok(doc) => doc,
        Err(err) => {
            log::warn!(
                "读取 Route [{}/{}] 现有 Status 失败，跳过本轮回写以避免抹除他方控制器状态: {err}",
                route.namespace,
                route.name
            );
            return;
        }
    };
    let existing_parents = existing_doc.as_ref().and_then(|v| {
        v.pointer("/status/parents")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    });
    let Some(payload) = build_route_status_patch(existing_parents, route, now) else {
        return;
    };
    if let Err(err) = k8s
        .patch_merge_json::<Value, Value>(&url, &payload, "Gateway API Route Status")
        .await
    {
        log::warn!(
            "回写 Route [{}/{}] Status 失败: {err}",
            route.namespace,
            route.name
        );
    }
}

fn condition_json(
    cond_type: &str,
    status_ok: bool,
    observed_generation: i64,
    last_transition_time: &str,
    reason: &str,
    message: &str,
) -> Value {
    json!({
        "type": cond_type,
        "status": bool_str(status_ok),
        "observedGeneration": observed_generation,
        "lastTransitionTime": last_transition_time,
        "reason": reason,
        "message": message
    })
}

/// 合并目标 conditions 与既有 conditions：仅在 `status` 翻转时刷新 `lastTransitionTime`。
fn merge_conditions_with_diff(
    existing: Option<&[Value]>,
    desired: Vec<Value>,
    now: &str,
) -> (Vec<Value>, bool) {
    let existing = existing.unwrap_or(&[]);
    let mut changed = existing.len() != desired.len();
    let mut merged = Vec::with_capacity(desired.len());

    for mut cond in desired {
        let cond_type = cond.get("type").and_then(Value::as_str).unwrap_or("");
        let cond_status = cond.get("status").and_then(Value::as_str).unwrap_or("");
        let prev = existing
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some(cond_type));

        match prev {
            Some(old) => {
                let old_status = old.get("status").and_then(Value::as_str).unwrap_or("");
                if old_status == cond_status
                    && let Some(old_ts) = old.get("lastTransitionTime").and_then(Value::as_str)
                {
                    cond["lastTransitionTime"] = json!(old_ts);
                } else {
                    cond["lastTransitionTime"] = json!(now);
                }
                if !condition_semantically_eq(old, &cond) {
                    changed = true;
                }
            }
            None => {
                cond["lastTransitionTime"] = json!(now);
                changed = true;
            }
        }
        merged.push(cond);
    }

    (merged, changed)
}

fn condition_semantically_eq(a: &Value, b: &Value) -> bool {
    const KEYS: [&str; 6] = [
        "type",
        "status",
        "observedGeneration",
        "lastTransitionTime",
        "reason",
        "message",
    ];
    KEYS.iter().all(|key| a.get(*key) == b.get(*key))
}

fn build_gateway_status_patch(
    existing_status: Option<&Value>,
    gw: &GatewayStatusUpdate,
    now: &str,
) -> Option<Value> {
    let existing_gw_conds = existing_status
        .and_then(|s| s.get("conditions"))
        .and_then(Value::as_array);
    let desired_gw_conds = vec![
        condition_json(
            "Accepted",
            gw.accepted,
            gw.observed_generation,
            now,
            if gw.accepted { "Accepted" } else { "Invalid" },
            "Gateway 已被 Galax 控制器接管",
        ),
        condition_json(
            "Programmed",
            gw.programmed,
            gw.observed_generation,
            now,
            if gw.programmed {
                "Programmed"
            } else {
                "Invalid"
            },
            "Gateway 配置已下发至数据面快照",
        ),
    ];
    let (merged_gw_conds, mut changed) =
        merge_conditions_with_diff(existing_gw_conds.map(Vec::as_slice), desired_gw_conds, now);

    let existing_listeners = existing_status
        .and_then(|s| s.get("listeners"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if existing_listeners.len() != gw.listeners.len() {
        changed = true;
    }

    let mut listener_statuses = Vec::with_capacity(gw.listeners.len());
    for l in &gw.listeners {
        let prev_listener = existing_listeners
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(l.name.as_str()));
        let prev_conds = prev_listener
            .and_then(|item| item.get("conditions"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let desired_conds = vec![
            condition_json(
                "Accepted",
                true,
                gw.observed_generation,
                now,
                "Accepted",
                "Listener 配置已接受",
            ),
            condition_json(
                "ResolvedRefs",
                l.resolved_refs_ok,
                gw.observed_generation,
                now,
                &l.resolved_refs_reason,
                &l.resolved_refs_message,
            ),
        ];
        let (merged_conds, conds_changed) =
            merge_conditions_with_diff(prev_conds, desired_conds, now);
        let prev_attached = prev_listener
            .and_then(|item| item.get("attachedRoutes"))
            .and_then(Value::as_i64);
        if conds_changed || prev_attached != Some(i64::from(l.attached_routes)) {
            changed = true;
        }
        listener_statuses.push(json!({
            "name": l.name,
            "supportedKinds": [
                { "group": "gateway.networking.k8s.io", "kind": "HTTPRoute" },
                { "group": "gateway.networking.k8s.io", "kind": "GRPCRoute" },
                { "group": "gateway.networking.k8s.io", "kind": "TLSRoute" }
            ],
            "attachedRoutes": l.attached_routes,
            "conditions": merged_conds
        }));
    }

    if !changed {
        return None;
    }
    Some(json!({
        "status": {
            "conditions": merged_gw_conds,
            "listeners": listener_statuses
        }
    }))
}

fn route_parent_ref_json(p: &RouteParentStatusUpdate) -> Value {
    let mut parent_ref = json!({
        "group": "gateway.networking.k8s.io",
        "kind": "Gateway",
        "namespace": p.parent_namespace,
        "name": p.parent_name
    });
    if let Some(sec) = &p.section_name {
        parent_ref["sectionName"] = json!(sec);
    }
    parent_ref
}

fn build_route_status_patch(
    existing_parents: Option<&[Value]>,
    route: &RouteStatusUpdate,
    now: &str,
) -> Option<Value> {
    let existing = existing_parents.unwrap_or(&[]);
    let mut merged_parents = Vec::with_capacity(existing.len().saturating_add(route.parents.len()));
    let mut existing_ours = Vec::new();
    for item in existing {
        let is_ours = item
            .get("controllerName")
            .and_then(Value::as_str)
            .is_some_and(|name| name == GALAX_CONTROLLER_NAME);
        if is_ours {
            existing_ours.push(item);
        } else {
            merged_parents.push(item.clone());
        }
    }

    let mut changed = existing_ours.len() != route.parents.len();
    for p in &route.parents {
        let parent_ref = route_parent_ref_json(p);
        let prev = existing_ours
            .iter()
            .copied()
            .find(|item| item.get("parentRef") == Some(&parent_ref));
        let prev_conds = prev
            .and_then(|item| item.get("conditions"))
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let desired_conds = vec![
            condition_json(
                "Accepted",
                p.accepted,
                route.observed_generation,
                now,
                &p.accepted_reason,
                &p.accepted_message,
            ),
            condition_json(
                "ResolvedRefs",
                p.resolved_refs_ok,
                route.observed_generation,
                now,
                &p.resolved_refs_reason,
                &p.resolved_refs_message,
            ),
        ];
        let (merged_conds, conds_changed) =
            merge_conditions_with_diff(prev_conds, desired_conds, now);
        if conds_changed {
            changed = true;
        }
        merged_parents.push(json!({
            "parentRef": parent_ref,
            "controllerName": GALAX_CONTROLLER_NAME,
            "conditions": merged_conds
        }));
    }

    if !changed {
        return None;
    }
    Some(json!({
        "status": {
            "parents": merged_parents
        }
    }))
}

#[inline]
fn bool_str(v: bool) -> &'static str {
    if v { "True" } else { "False" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_conditions_preserves_transition_time_and_detects_diff() {
        let existing = vec![json!({
            "type": "Accepted",
            "status": "True",
            "observedGeneration": 1,
            "lastTransitionTime": "2026-01-01T00:00:00Z",
            "reason": "Accepted",
            "message": "ok"
        })];

        // 完全无变化：保持原 lastTransitionTime 且 changed = false
        let same = vec![condition_json(
            "Accepted",
            true,
            1,
            "2026-02-02T00:00:00Z",
            "Accepted",
            "ok",
        )];
        let (merged, changed) =
            merge_conditions_with_diff(Some(&existing), same, "2026-02-02T00:00:00Z");
        assert!(!changed);
        assert_eq!(merged[0]["lastTransitionTime"], "2026-01-01T00:00:00Z");

        // 仅 reason 变化：保持原 lastTransitionTime 但 changed = true
        let reason_changed = vec![condition_json(
            "Accepted",
            true,
            2,
            "2026-02-02T00:00:00Z",
            "Updated",
            "ok",
        )];
        let (merged, changed) =
            merge_conditions_with_diff(Some(&existing), reason_changed, "2026-02-02T00:00:00Z");
        assert!(changed);
        assert_eq!(merged[0]["lastTransitionTime"], "2026-01-01T00:00:00Z");

        // status 翻转：刷新 lastTransitionTime 且 changed = true
        let flipped = vec![condition_json(
            "Accepted",
            false,
            2,
            "2026-02-02T00:00:00Z",
            "Invalid",
            "bad",
        )];
        let (merged, changed) =
            merge_conditions_with_diff(Some(&existing), flipped, "2026-02-02T00:00:00Z");
        assert!(changed);
        assert_eq!(merged[0]["lastTransitionTime"], "2026-02-02T00:00:00Z");
    }

    #[test]
    fn build_route_status_patch_keeps_other_controllers_and_skips_noop() {
        let route = RouteStatusUpdate {
            kind: RouteResourceKind::Http,
            namespace: "default".to_string(),
            name: "demo".to_string(),
            observed_generation: 3,
            parents: vec![RouteParentStatusUpdate {
                parent_namespace: "default".to_string(),
                parent_name: "gw".to_string(),
                section_name: Some("http".to_string()),
                accepted: true,
                accepted_reason: "Accepted".to_string(),
                accepted_message: "ok".to_string(),
                resolved_refs_ok: true,
                resolved_refs_reason: "ResolvedRefs".to_string(),
                resolved_refs_message: "ok".to_string(),
            }],
        };

        let existing = vec![
            json!({
                "controllerName": "other.io/controller",
                "parentRef": { "name": "other-gw" },
                "conditions": []
            }),
            json!({
                "controllerName": GALAX_CONTROLLER_NAME,
                "parentRef": {
                    "group": "gateway.networking.k8s.io",
                    "kind": "Gateway",
                    "namespace": "default",
                    "name": "gw",
                    "sectionName": "http"
                },
                "conditions": [
                    {
                        "type": "Accepted",
                        "status": "True",
                        "observedGeneration": 3,
                        "lastTransitionTime": "2026-01-01T00:00:00Z",
                        "reason": "Accepted",
                        "message": "ok"
                    },
                    {
                        "type": "ResolvedRefs",
                        "status": "True",
                        "observedGeneration": 3,
                        "lastTransitionTime": "2026-01-01T00:00:00Z",
                        "reason": "ResolvedRefs",
                        "message": "ok"
                    }
                ]
            }),
        ];

        assert!(
            build_route_status_patch(Some(&existing), &route, "2026-03-03T00:00:00Z").is_none(),
            "与现有状态完全一致时应跳过 PATCH"
        );

        let mut updated_route = route;
        updated_route.observed_generation = 4;
        let patch =
            build_route_status_patch(Some(&existing), &updated_route, "2026-03-03T00:00:00Z")
                .expect("observedGeneration 变化时应生成 PATCH");
        let parents = patch["status"]["parents"].as_array().unwrap();
        assert_eq!(parents.len(), 2);
        assert_eq!(parents[0]["controllerName"], "other.io/controller");
        assert_eq!(parents[1]["controllerName"], GALAX_CONTROLLER_NAME);
        assert_eq!(
            parents[1]["conditions"][0]["lastTransitionTime"],
            "2026-01-01T00:00:00Z"
        );
    }
}
