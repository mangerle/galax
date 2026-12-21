//! Kubernetes Gateway API `ReferenceGrant` 跨命名空间引用授权校验器。
//!
//! # 设计原理（Why）
//! Gateway API 规范强制要求：凡是跨命名空间的 `backendRefs`（Route -> Service）
//! 或 `tls.certificateRefs`（Gateway -> Secret），目标命名空间内必须存在显式匹配的
//! `ReferenceGrant`；否则必须拒绝挂载并返回标准诊断原因 `RefNotPermitted`，
//! 防止低权限命名空间越权窃取其他命名空间的 TLS 私钥或绕过网络边界访问内部服务。

use super::model::ReferenceGrantResource;

/// 标准 Gateway API 跨命名空间拒绝原因常量。
pub(super) const REASON_REF_NOT_PERMITTED: &str = "RefNotPermitted";

/// 跨命名空间引用校验请求。
pub(super) struct CrossNamespaceRef<'a> {
    pub from_group: &'a str,
    pub from_kind: &'a str,
    pub from_namespace: &'a str,
    pub to_group: &'a str,
    pub to_kind: &'a str,
    pub to_namespace: &'a str,
    pub to_name: &'a str,
}

/// 预索引的 `ReferenceGrant` 集合，用于 O(G) 快速判定跨命名空间引用是否合法。
pub(super) struct ReferenceGrantIndex<'a> {
    grants: &'a [ReferenceGrantResource],
}

impl<'a> ReferenceGrantIndex<'a> {
    pub(super) fn new(grants: &'a [ReferenceGrantResource]) -> Self {
        Self { grants }
    }

    /// 校验目标引用是否被允许：
    /// - 同命名空间引用直接允许；
    /// - 跨命名空间引用必须在 `to_namespace` 中命中至少一条同时匹配 `from` 与 `to` 的 `ReferenceGrant`。
    pub(super) fn is_permitted(&self, query: &CrossNamespaceRef<'_>) -> bool {
        if query.from_namespace == query.to_namespace {
            return true;
        }
        let target_to_group = normalize_group(query.to_group);
        let target_from_group = normalize_group(query.from_group);

        self.grants.iter().any(|grant| {
            let grant_ns = effective_ns(&grant.metadata.namespace);
            if grant_ns != query.to_namespace {
                return false;
            }
            let from_matched = grant.spec.from.iter().any(|f| {
                normalize_group(&f.group) == target_from_group
                    && f.kind == query.from_kind
                    && effective_ns(&f.namespace) == query.from_namespace
            });
            if !from_matched {
                return false;
            }
            grant.spec.to.iter().any(|t| {
                normalize_group(&t.group) == target_to_group
                    && t.kind == query.to_kind
                    && match t.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(exact) => exact == query.to_name,
                        None => true,
                    }
            })
        })
    }
}

#[inline]
fn normalize_group(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed == "core" { "" } else { trimmed }
}

#[inline]
fn effective_ns(ns: &str) -> &str {
    let trimmed = ns.trim();
    if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::kubernetes::model::{
        ObjectMeta, ReferenceGrantFrom, ReferenceGrantSpec, ReferenceGrantTo,
    };

    #[test]
    fn cross_namespace_reference_requires_matching_grant() {
        let grants = vec![ReferenceGrantResource {
            metadata: ObjectMeta {
                name: "allow-app-to-certs".to_string(),
                namespace: "certs".to_string(),
                ..ObjectMeta::default()
            },
            spec: ReferenceGrantSpec {
                from: vec![ReferenceGrantFrom {
                    group: "gateway.networking.k8s.io".to_string(),
                    kind: "Gateway".to_string(),
                    namespace: "edge".to_string(),
                }],
                to: vec![ReferenceGrantTo {
                    group: "".to_string(),
                    kind: "Secret".to_string(),
                    name: Some("api-tls".to_string()),
                }],
            },
        }];

        let idx = ReferenceGrantIndex::new(&grants);

        // 同命名空间无需 grant
        assert!(idx.is_permitted(&CrossNamespaceRef {
            from_group: "gateway.networking.k8s.io",
            from_kind: "HTTPRoute",
            from_namespace: "app",
            to_group: "",
            to_kind: "Service",
            to_namespace: "app",
            to_name: "svc-a",
        }));

        // 命中精确 Secret grant
        assert!(idx.is_permitted(&CrossNamespaceRef {
            from_group: "gateway.networking.k8s.io",
            from_kind: "Gateway",
            from_namespace: "edge",
            to_group: "",
            to_kind: "Secret",
            to_namespace: "certs",
            to_name: "api-tls",
        }));

        // 未授权的其他 Secret 名称必须拒绝
        assert!(!idx.is_permitted(&CrossNamespaceRef {
            from_group: "gateway.networking.k8s.io",
            from_kind: "Gateway",
            from_namespace: "edge",
            to_group: "",
            to_kind: "Secret",
            to_namespace: "certs",
            to_name: "other-secret",
        }));

        // 未授权的跨命名空间 Service 必须拒绝
        assert!(!idx.is_permitted(&CrossNamespaceRef {
            from_group: "gateway.networking.k8s.io",
            from_kind: "HTTPRoute",
            from_namespace: "app",
            to_group: "",
            to_kind: "Service",
            to_namespace: "backend",
            to_name: "payments",
        }));
    }
}
