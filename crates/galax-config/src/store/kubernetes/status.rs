//! Kubernetes Gateway API Status 回写控制器与 `coordination.k8s.io/v1` Lease 选主器。
//!
//! # 设计原理（Why）
//! - Gateway API Conformance 要求控制器向 `GatewayClass`、`Gateway`、`HTTPRoute` 等资源的
//!   `/status` 子资源回写 `Accepted`、`Programmed`、`ResolvedRefs` 及 `attachedRoutes`；
//! - 多副本部署时，多个网关 Pod 同时 PATCH `/status` 会引发乐观锁冲突与写入风暴。
//!   通过标准 K8s `Lease` 对象执行轻量 Leader Election，仅持有租约的 Leader 副本执行 Status 回写，
//!   其余副本保持纯只读消费。

use std::time::{SystemTime, UNIX_EPOCH};

use galax_common::k8s::K8sHttpClient;
use serde_json::{Value, json};

use super::model::{LeaseMeta, LeaseResource, LeaseSpec};

/// Galax Gateway API 默认控制器标识。
pub(super) const GALAX_CONTROLLER_NAME: &str = "galax.io/gateway-controller";
/// 默认 Lease 租约有效期（秒）。
const DEFAULT_LEASE_DURATION_SECS: i32 = 15;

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

/// 基于 `coordination.k8s.io/v1` `Lease` 的轻量多副本选主器。
pub(super) struct K8sLeaseElector {
    namespace: String,
    lease_name: String,
    holder_identity: String,
    lease_duration_secs: i32,
}

impl K8sLeaseElector {
    pub(super) fn new(namespace: String, lease_name: String, holder_identity: String) -> Self {
        Self {
            namespace,
            lease_name,
            holder_identity,
            lease_duration_secs: DEFAULT_LEASE_DURATION_SECS,
        }
    }

    /// 尝试获取或续约 Lease；返回 `true` 表示当前副本为 Leader，有权执行 Status 回写。
    pub(super) async fn try_acquire_or_renew(&self, k8s: &K8sHttpClient) -> bool {
        let base = k8s.base_url();
        let list_url = format!(
            "{base}/apis/coordination.k8s.io/v1/namespaces/{}/leases",
            self.namespace
        );
        let item_url = format!("{list_url}/{}", self.lease_name);
        let now_rfc3339 = format_rfc3339_utc_now();

        match k8s
            .get_json_opt::<LeaseResource>(&item_url, "Gateway API Leader Lease")
            .await
        {
            Ok(None) => {
                // Lease 尚不存在，尝试原子创建
                let new_lease = LeaseResource {
                    metadata: LeaseMeta {
                        name: self.lease_name.clone(),
                        namespace: self.namespace.clone(),
                        resource_version: None,
                    },
                    spec: LeaseSpec {
                        holder_identity: Some(self.holder_identity.clone()),
                        lease_duration_seconds: Some(self.lease_duration_secs),
                        acquire_time: Some(now_rfc3339.clone()),
                        renew_time: Some(now_rfc3339),
                        lease_transitions: Some(0),
                    },
                    ..LeaseResource::default()
                };
                match k8s
                    .post_json::<LeaseResource, Value>(
                        &list_url,
                        &new_lease,
                        "创建 Gateway API Leader Lease",
                    )
                    .await
                {
                    Ok(_) => true,
                    Err(err) => {
                        log::debug!("创建 Gateway API Leader Lease 未抢占成功: {err}");
                        false
                    }
                }
            }
            Ok(Some(mut existing)) => {
                let is_self =
                    existing.spec.holder_identity.as_deref() == Some(self.holder_identity.as_str());
                let expired = is_lease_expired(&existing.spec, self.lease_duration_secs);
                if !is_self && !expired {
                    return false;
                }

                let transitions = existing.spec.lease_transitions.unwrap_or(0);
                existing.spec.holder_identity = Some(self.holder_identity.clone());
                existing.spec.lease_duration_seconds = Some(self.lease_duration_secs);
                existing.spec.renew_time = Some(now_rfc3339.clone());
                if !is_self {
                    existing.spec.acquire_time = Some(now_rfc3339);
                    existing.spec.lease_transitions = Some(transitions.saturating_add(1));
                }

                match k8s
                    .put_json::<LeaseResource, Value>(
                        &item_url,
                        &existing,
                        "续约 Gateway API Leader Lease",
                    )
                    .await
                {
                    Ok(_) => true,
                    Err(err) => {
                        log::debug!("更新 Gateway API Leader Lease 冲突或失败: {err}");
                        false
                    }
                }
            }
            Err(err) => {
                log::warn!("读取 Gateway API Leader Lease 失败，本轮跳过 Status 回写: {err}");
                false
            }
        }
    }
}

/// 将编译阶段产出的 Status 计划通过 `PATCH .../status` 回写至 Kubernetes API Server。
pub(super) async fn reconcile_gateway_api_status(k8s: &K8sHttpClient, plan: &GatewayApiStatusPlan) {
    let base = k8s.base_url();
    let now = format_rfc3339_utc_now();

    for gc in &plan.gateway_classes {
        let url = format!(
            "{base}/apis/gateway.networking.k8s.io/v1/gatewayclasses/{}/status",
            gc.name
        );
        let payload = json!({
            "status": {
                "conditions": [{
                    "type": "Accepted",
                    "status": bool_str(gc.accepted),
                    "observedGeneration": gc.observed_generation,
                    "lastTransitionTime": now,
                    "reason": gc.reason,
                    "message": gc.message
                }]
            }
        });
        if let Err(err) = k8s
            .patch_merge_json::<Value, Value>(&url, &payload, "GatewayClass Status")
            .await
        {
            log::warn!("回写 GatewayClass [{}] Status 失败: {err}", gc.name);
        }
    }

    for gw in &plan.gateways {
        let url = format!(
            "{base}/apis/gateway.networking.k8s.io/v1/namespaces/{}/gateways/{}/status",
            gw.namespace, gw.name
        );
        let listener_statuses: Vec<Value> = gw
            .listeners
            .iter()
            .map(|l| {
                json!({
                    "name": l.name,
                    "supportedKinds": [
                        { "group": "gateway.networking.k8s.io", "kind": "HTTPRoute" },
                        { "group": "gateway.networking.k8s.io", "kind": "GRPCRoute" },
                        { "group": "gateway.networking.k8s.io", "kind": "TLSRoute" }
                    ],
                    "attachedRoutes": l.attached_routes,
                    "conditions": [
                        {
                            "type": "Accepted",
                            "status": "True",
                            "observedGeneration": gw.observed_generation,
                            "lastTransitionTime": now,
                            "reason": "Accepted",
                            "message": "Listener 配置已接受"
                        },
                        {
                            "type": "ResolvedRefs",
                            "status": bool_str(l.resolved_refs_ok),
                            "observedGeneration": gw.observed_generation,
                            "lastTransitionTime": now,
                            "reason": l.resolved_refs_reason,
                            "message": l.resolved_refs_message
                        }
                    ]
                })
            })
            .collect();

        let payload = json!({
            "status": {
                "conditions": [
                    {
                        "type": "Accepted",
                        "status": bool_str(gw.accepted),
                        "observedGeneration": gw.observed_generation,
                        "lastTransitionTime": now,
                        "reason": if gw.accepted { "Accepted" } else { "Invalid" },
                        "message": "Gateway 已被 Galax 控制器接管"
                    },
                    {
                        "type": "Programmed",
                        "status": bool_str(gw.programmed),
                        "observedGeneration": gw.observed_generation,
                        "lastTransitionTime": now,
                        "reason": if gw.programmed { "Programmed" } else { "Invalid" },
                        "message": "Gateway 配置已下发至数据面快照"
                    }
                ],
                "listeners": listener_statuses
            }
        });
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

    for route in &plan.routes {
        let (ver, plural) = route.kind.api_version_plural();
        let url = format!(
            "{base}/apis/gateway.networking.k8s.io/{ver}/namespaces/{}/{plural}/{}/status",
            route.namespace, route.name
        );
        let parents: Vec<Value> = route
            .parents
            .iter()
            .map(|p| {
                let mut parent_ref = json!({
                    "group": "gateway.networking.k8s.io",
                    "kind": "Gateway",
                    "namespace": p.parent_namespace,
                    "name": p.parent_name
                });
                if let Some(sec) = &p.section_name {
                    parent_ref["sectionName"] = json!(sec);
                }
                json!({
                    "parentRef": parent_ref,
                    "controllerName": GALAX_CONTROLLER_NAME,
                    "conditions": [
                        {
                            "type": "Accepted",
                            "status": bool_str(p.accepted),
                            "observedGeneration": route.observed_generation,
                            "lastTransitionTime": now,
                            "reason": p.accepted_reason,
                            "message": p.accepted_message
                        },
                        {
                            "type": "ResolvedRefs",
                            "status": bool_str(p.resolved_refs_ok),
                            "observedGeneration": route.observed_generation,
                            "lastTransitionTime": now,
                            "reason": p.resolved_refs_reason,
                            "message": p.resolved_refs_message
                        }
                    ]
                })
            })
            .collect();

        let payload = json!({
            "status": {
                "parents": parents
            }
        });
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
}

#[inline]
fn bool_str(v: bool) -> &'static str {
    if v { "True" } else { "False" }
}

/// 生成 UTC RFC3339 微秒时间戳（兼容 K8s MicroTime 与 Time 字段）。
fn format_rfc3339_utc_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();
    let (year, month, day, hour, min, sec) = unix_secs_to_utc_ymd_hms(secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}Z")
}

/// 判断 Lease 是否已超过 `leaseDurationSeconds` 过期（纯 UTC 时间解析，零额外依赖）。
fn is_lease_expired(spec: &LeaseSpec, fallback_duration: i32) -> bool {
    let Some(renew_str) = spec.renew_time.as_deref() else {
        return true;
    };
    let Some(renew_secs) = parse_rfc3339_utc_secs(renew_str) else {
        return true;
    };
    let duration = i64::from(
        spec.lease_duration_seconds
            .unwrap_or(fallback_duration)
            .max(1),
    );
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    now_secs.saturating_sub(renew_secs) > duration
}

fn unix_secs_to_utc_ymd_hms(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Howard Hinnant 公历转换算法（无闰秒，精确覆盖公元 1970..9999）
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64 + era * 400) as i32;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, min, sec)
}

fn parse_rfc3339_utc_secs(s: &str) -> Option<i64> {
    // 期望格式: YYYY-MM-DDTHH:MM:SS(.frac)?Z
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;

    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}
