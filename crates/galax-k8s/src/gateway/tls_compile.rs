//! Kubernetes Gateway Listener `tls.certificateRefs` -> Galax `CertificateConfig`/`DomainConfig` 编译器。
//!
//! # 设计原理（Why）
//! 原生对接 K8s `cert-manager` 等证书签发器：直接消费 `kubernetes.io/tls` Secret 中的
//! `tls.crt` 与 `tls.key`，并强制通过 [`ReferenceGrantIndex`] 校验跨命名空间引用，
//! 复用数据面 `TlsCertificateManager::reconcile` 实现零重启 TLS 热轮换。

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use galax_model::{CertificateConfig, DomainConfig, HttpsMode, SecretString};

use super::model::{GatewayResource, SecretResource};
use super::reference_grant::{CrossNamespaceRef, REASON_REF_NOT_PERMITTED, ReferenceGrantIndex};

/// 单个 Listener 的 TLS 解析诊断结果（用于同步回写 `Gateway.status.listeners[].conditions`）。
#[derive(Debug, Clone)]
pub(super) struct ListenerTlsDiagnostic {
    pub resolved_refs_ok: bool,
    pub reason: &'static str,
    pub message: String,
}

impl ListenerTlsDiagnostic {
    pub(super) fn ok() -> Self {
        Self {
            resolved_refs_ok: true,
            reason: "ResolvedRefs",
            message: "Listener 引用解析成功".to_string(),
        }
    }
}

/// Gateway Listener TLS 编译产物。
pub(super) struct CompiledGatewayTls {
    pub certificates: Vec<CertificateConfig>,
    pub domains: Vec<DomainConfig>,
    pub diagnostics: HashMap<(String, String, String), ListenerTlsDiagnostic>,
}

/// 编译全部目标 Gateway 的 Listener TLS 配置，产出证书、域名绑定及按 `(gw_ns, gw_name, listener_name)` 索引的诊断。
pub(super) fn compile_gateway_tls_resources(
    gateways: &[GatewayResource],
    secrets: &[SecretResource],
    grants: &ReferenceGrantIndex<'_>,
) -> CompiledGatewayTls {
    let secret_map: HashMap<(&str, &str), &SecretResource> = secrets
        .iter()
        .map(|s| {
            let ns = effective_ns(&s.metadata.namespace);
            ((ns, s.metadata.name.as_str()), s)
        })
        .collect();

    let mut certs = Vec::new();
    let mut seen_cert_ids = HashSet::new();
    let mut domains = Vec::new();
    let mut seen_domain_hosts = HashSet::new();
    let mut diagnostics = HashMap::new();

    for gw in gateways {
        let gw_ns = effective_ns(&gw.metadata.namespace);
        for listener in &gw.spec.listeners {
            let key = (
                gw_ns.to_string(),
                gw.metadata.name.clone(),
                listener.name.clone(),
            );
            let Some(tls) = &listener.tls else {
                diagnostics.insert(key, ListenerTlsDiagnostic::ok());
                continue;
            };
            if tls.certificate_refs.is_empty() {
                diagnostics.insert(key, ListenerTlsDiagnostic::ok());
                continue;
            }

            let mut listener_diag = ListenerTlsDiagnostic::ok();
            let mut bound_cert_id: Option<String> = None;

            for cert_ref in &tls.certificate_refs {
                let ref_group = cert_ref.group.as_deref().unwrap_or("");
                let ref_kind = cert_ref.kind.as_deref().unwrap_or("Secret");
                if !ref_group.is_empty() || ref_kind != "Secret" {
                    listener_diag = ListenerTlsDiagnostic {
                        resolved_refs_ok: false,
                        reason: "InvalidCertificateRef",
                        message: format!(
                            "Listener [{}] 引用了不支持的证书对象类型 [{ref_group}/{ref_kind}]",
                            listener.name
                        ),
                    };
                    continue;
                }

                let target_ns = cert_ref
                    .namespace
                    .as_deref()
                    .map(effective_ns)
                    .unwrap_or(gw_ns);

                // 强制校验跨命名空间 ReferenceGrant
                let permitted = grants.is_permitted(&CrossNamespaceRef {
                    from_group: "gateway.networking.k8s.io",
                    from_kind: "Gateway",
                    from_namespace: gw_ns,
                    to_group: "",
                    to_kind: "Secret",
                    to_namespace: target_ns,
                    to_name: &cert_ref.name,
                });
                if !permitted {
                    log::warn!(
                        "Gateway [{gw_ns}/{}] Listener [{}] 跨命名空间引用 Secret [{target_ns}/{}] 未命中 ReferenceGrant，拒绝挂载 ({REASON_REF_NOT_PERMITTED})",
                        gw.metadata.name,
                        listener.name,
                        cert_ref.name
                    );
                    listener_diag = ListenerTlsDiagnostic {
                        resolved_refs_ok: false,
                        reason: REASON_REF_NOT_PERMITTED,
                        message: format!(
                            "跨命名空间引用 Secret [{target_ns}/{}] 缺少合法 ReferenceGrant",
                            cert_ref.name
                        ),
                    };
                    continue;
                }

                let Some(secret) = secret_map.get(&(target_ns, cert_ref.name.as_str())) else {
                    listener_diag = ListenerTlsDiagnostic {
                        resolved_refs_ok: false,
                        reason: "InvalidCertificateRef",
                        message: format!("未找到引用的 TLS Secret [{target_ns}/{}]", cert_ref.name),
                    };
                    continue;
                };

                match decode_tls_secret(target_ns, secret) {
                    Ok(cert_cfg) => {
                        let cert_id = cert_cfg.id.clone();
                        if seen_cert_ids.insert(cert_id.clone()) {
                            certs.push(cert_cfg);
                        }
                        if bound_cert_id.is_none() {
                            bound_cert_id = Some(cert_id);
                        }
                    }
                    Err(reason_msg) => {
                        listener_diag = ListenerTlsDiagnostic {
                            resolved_refs_ok: false,
                            reason: "InvalidCertificateRef",
                            message: reason_msg,
                        };
                    }
                }
            }

            if let Some(cert_id) = bound_cert_id {
                let host = listener
                    .hostname
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("*")
                    .to_ascii_lowercase();
                if seen_domain_hosts.insert(host.clone()) {
                    domains.push(DomainConfig {
                        host,
                        certificate_id: Some(cert_id),
                        https_mode: HttpsMode::default(),
                        client_auth: None,
                    });
                }
            }

            diagnostics.insert(key, listener_diag);
        }
    }

    certs.sort_by(|a, b| a.id.cmp(&b.id));
    domains.sort_by(|a, b| a.host.cmp(&b.host));
    CompiledGatewayTls {
        certificates: certs,
        domains,
        diagnostics,
    }
}

fn decode_tls_secret(ns: &str, secret: &SecretResource) -> Result<CertificateConfig, String> {
    let cert_b64 = secret
        .data
        .get("tls.crt")
        .ok_or_else(|| format!("Secret [{ns}/{}] 缺少 tls.crt 字段", secret.metadata.name))?;
    let key_b64 = secret
        .data
        .get("tls.key")
        .ok_or_else(|| format!("Secret [{ns}/{}] 缺少 tls.key 字段", secret.metadata.name))?;

    let cert_bytes = STANDARD.decode(cert_b64.trim()).map_err(|err| {
        format!(
            "Secret [{ns}/{}] tls.crt Base64 解码失败: {err}",
            secret.metadata.name
        )
    })?;
    let key_bytes = STANDARD.decode(key_b64.trim()).map_err(|err| {
        format!(
            "Secret [{ns}/{}] tls.key Base64 解码失败: {err}",
            secret.metadata.name
        )
    })?;

    let cert_pem = String::from_utf8(cert_bytes).map_err(|err| {
        format!(
            "Secret [{ns}/{}] tls.crt 非合法 UTF-8 PEM: {err}",
            secret.metadata.name
        )
    })?;
    let key_pem = String::from_utf8(key_bytes).map_err(|err| {
        format!(
            "Secret [{ns}/{}] tls.key 非合法 UTF-8 PEM: {err}",
            secret.metadata.name
        )
    })?;

    Ok(CertificateConfig {
        id: format!("k8s-secret-{ns}-{}", secret.metadata.name),
        cert: cert_pem,
        key: SecretString::from(key_pem),
    })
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
