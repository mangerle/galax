//! 网关 TLS 证书管理器（支持按 SNI 热重载与域名级 mTLS）与 Pingora 握手回调实现。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use log::{debug, error, info};
use openssl::ssl::{NameType, SslContext};
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;

use crate::engine::GatewayGeneration;
use galax_model::{CertificateConfig, DomainConfig};

mod client_cert;
mod context;

pub(crate) use client_cert::{MTLS_HEADERS, extract_client_cert_info, has_client_cert_or_error};
use context::{
    CertFingerprint, CertMaterial, ClientAuthSpec, active_client_auth, ascii_lowercase_stack,
    build_ssl_context_from_pem, compute_cert_fingerprint, compute_mtls_fingerprint, load_ca_bytes,
    load_cert_material, mtls_context_key,
};

struct ResolvedDomainMtls {
    context_key: String,
    fingerprint: CertFingerprint,
    ca_bytes: Vec<u8>,
    forward_headers: bool,
    mode: galax_model::ClientAuthMode,
    verify_depth: Option<u32>,
}

enum DomainBinding {
    Plain {
        host: String,
        cert_id: String,
    },
    Mtls {
        host: String,
        cert_id: String,
        mtls: ResolvedDomainMtls,
    },
}

struct PreparedDefaultCert {
    fingerprint: Option<CertFingerprint>,
    bytes: Option<(Vec<u8>, Vec<u8>)>,
}

fn resolve_domain_binding(
    domain: &DomainConfig,
    cert_fingerprints: &HashMap<String, CertFingerprint>,
) -> Result<Option<DomainBinding>> {
    let Some(cert_id) = &domain.certificate_id else {
        return Ok(None);
    };
    let host = domain.host.trim().to_ascii_lowercase();
    let Some(auth) = active_client_auth(domain) else {
        return Ok(Some(DomainBinding::Plain {
            host,
            cert_id: cert_id.clone(),
        }));
    };
    let ca_path = auth
        .ca_cert
        .as_deref()
        .with_context(|| format!("域名 [{host}] 启用 mTLS 但缺少 ca_cert"))?;
    let ca_bytes = load_ca_bytes(&host, ca_path)?;
    let cert_fp = cert_fingerprints
        .get(cert_id)
        .copied()
        .with_context(|| format!("域名 [{host}] 绑定的证书 [{cert_id}] 不存在"))?;
    let context_key = mtls_context_key(cert_id, &host);
    let fingerprint = compute_mtls_fingerprint(cert_fp, &ca_bytes, auth.mode, auth.verify_depth);
    Ok(Some(DomainBinding::Mtls {
        host,
        cert_id: cert_id.clone(),
        mtls: ResolvedDomainMtls {
            context_key,
            fingerprint,
            ca_bytes,
            forward_headers: auth.forward_headers,
            mode: auth.mode,
            verify_depth: auth.verify_depth,
        },
    }))
}

fn read_default_cert(default_cert_paths: Option<(&str, &str)>) -> Result<PreparedDefaultCert> {
    let Some((cert_path, key_path)) = default_cert_paths else {
        return Ok(PreparedDefaultCert {
            fingerprint: None,
            bytes: None,
        });
    };
    if cert_path.is_empty() || key_path.is_empty() {
        return Ok(PreparedDefaultCert {
            fingerprint: None,
            bytes: None,
        });
    }
    let cert_bytes =
        fs::read(cert_path).with_context(|| format!("读取默认证书链文件 [{cert_path}] 失败"))?;
    let key_bytes =
        fs::read(key_path).with_context(|| format!("读取默认私钥文件 [{key_path}] 失败"))?;
    let fingerprint = compute_cert_fingerprint(&cert_bytes, &key_bytes);
    Ok(PreparedDefaultCert {
        fingerprint: Some(fingerprint),
        bytes: Some((cert_bytes, key_bytes)),
    })
}

/// 证书上下文管理器，负责域名与 SSL 证书上下文（含域名级 mTLS）的映射管理。
pub struct TlsCertificateManager {
    /// 通配符条目（含 `*`）→ 上下文 key 映射（普通 TLS 为 cert_id，mTLS 为 `cert_id#mtls:host`）。
    wildcard_cert_by_pattern: HashMap<String, String>,
    /// 小写化精确域名 → 上下文 key。
    exact_cert_by_lower_domain: HashMap<String, String>,
    /// 启用 mTLS 且开启 `forward_headers` 的精确/通配域名集合。
    mtls_forward_exact_hosts: HashSet<String>,
    mtls_forward_wildcards: Vec<String>,
    /// 上下文 key → 预构建 OpenSSL `SslContext`。
    cert_contexts: HashMap<String, SslContext>,
    /// 证书 ID → 证书与私钥内容的 SHA-256 指纹（用于热重载精准增量复用，不常驻明文私钥）。
    cert_fingerprints: HashMap<String, CertFingerprint>,
    /// mTLS 上下文 key → 组合指纹（证书 + 客户端 CA + 校验模式与深度）。
    mtls_fingerprints: HashMap<String, CertFingerprint>,
    /// 默认证书内容 SHA-256 指纹快照，用于原地轮换检测与复用 `default_context`。
    default_cert_fingerprint: Option<CertFingerprint>,
    /// 默认证书的 `SslContext`，作为客户端未提供 SNI 或 SNI 匹配失败时的兜底证书。
    pub default_context: Option<SslContext>,
}

impl TlsCertificateManager {
    /// 从证书与域名配置构建证书管理器，在加载期暴露全部解析错误。
    ///
    /// # Errors
    /// 证书/私钥/CA 读取、PEM 解析或私钥匹配校验失败时返回错误。
    pub fn new(
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
    ) -> Result<Self> {
        Self::reconcile_inner(certificates, domains, default_cert_paths, None)?
            .context("新建 TLS 证书管理器必须返回实例")
    }

    /// 单次读盘协调热重载：若全部证书、CA、域名绑定与默认证书均与当前一致则返回 `Ok(None)`；
    /// 若存在任何变化，直接复用本轮读入的内存 PEM 字节增量重建，彻底消除“先读盘比对、再读盘重建”的双倍 IO 与 TOCTOU。
    ///
    /// # Errors
    /// 任一证书/私钥/CA 文件读取失败或 OpenSSL 解析校验失败时返回错误。
    pub fn reconcile(
        &self,
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
    ) -> Result<Option<Self>> {
        Self::reconcile_inner(certificates, domains, default_cert_paths, Some(self))
    }

    fn matches_prepared_state(
        &self,
        cert_fps: &HashMap<String, CertFingerprint>,
        bindings: &[DomainBinding],
        default_fp: Option<CertFingerprint>,
    ) -> bool {
        if self.default_cert_fingerprint != default_fp
            || self.cert_fingerprints.len() != cert_fps.len()
        {
            return false;
        }
        for (id, fp) in cert_fps {
            if self.cert_fingerprints.get(id) != Some(fp) {
                return false;
            }
        }
        let (mut ex, mut wc, mut mtls_cnt, mut fw_ex, mut fw_wc) = (0usize, 0, 0, 0, 0);
        for binding in bindings {
            let (host, context_key) = match binding {
                DomainBinding::Plain { host, cert_id } => (host.as_str(), cert_id.as_str()),
                DomainBinding::Mtls { host, mtls, .. } => {
                    if self.mtls_fingerprints.get(&mtls.context_key) != Some(&mtls.fingerprint) {
                        return false;
                    }
                    mtls_cnt += 1;
                    if mtls.forward_headers {
                        if !self.contains_forward_host(host) {
                            return false;
                        }
                        if host.contains('*') {
                            fw_wc += 1;
                        } else {
                            fw_ex += 1;
                        }
                    }
                    (host.as_str(), mtls.context_key.as_str())
                }
            };
            if host.contains('*') {
                if self.wildcard_cert_by_pattern.get(host).map(String::as_str) != Some(context_key)
                {
                    return false;
                }
                wc += 1;
            } else {
                if self
                    .exact_cert_by_lower_domain
                    .get(host)
                    .map(String::as_str)
                    != Some(context_key)
                {
                    return false;
                }
                ex += 1;
            }
        }
        ex == self.exact_cert_by_lower_domain.len()
            && wc == self.wildcard_cert_by_pattern.len()
            && mtls_cnt == self.mtls_fingerprints.len()
            && fw_ex == self.mtls_forward_exact_hosts.len()
            && fw_wc == self.mtls_forward_wildcards.len()
    }

    fn contains_forward_host(&self, host: &str) -> bool {
        if host.contains('*') {
            self.mtls_forward_wildcards.iter().any(|p| p == host)
        } else {
            self.mtls_forward_exact_hosts.contains(host)
        }
    }

    fn reconcile_inner(
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
        prev: Option<&Self>,
    ) -> Result<Option<Self>> {
        let mut cert_materials: Vec<(&CertificateConfig, CertFingerprint, CertMaterial<'_>)> =
            Vec::with_capacity(certificates.len());
        let mut cert_fingerprints = HashMap::with_capacity(certificates.len());
        for c in certificates {
            let material = load_cert_material(c)?;
            let fp = material.fingerprint();
            cert_fingerprints.insert(c.id.clone(), fp);
            cert_materials.push((c, fp, material));
        }

        let mut bindings = Vec::with_capacity(domains.len());
        for d in domains {
            if let Some(binding) = resolve_domain_binding(d, &cert_fingerprints)? {
                bindings.push(binding);
            }
        }

        let default_prepared = read_default_cert(default_cert_paths)?;
        if let Some(prev_mgr) = prev
            && prev_mgr.matches_prepared_state(
                &cert_fingerprints,
                &bindings,
                default_prepared.fingerprint,
            )
        {
            return Ok(None);
        }

        Ok(Some(Self::build_from_prepared(
            cert_materials,
            cert_fingerprints,
            bindings,
            default_prepared,
            prev,
        )?))
    }

    fn build_from_prepared(
        cert_materials: Vec<(&CertificateConfig, CertFingerprint, CertMaterial<'_>)>,
        cert_fingerprints: HashMap<String, CertFingerprint>,
        bindings: Vec<DomainBinding>,
        default_prepared: PreparedDefaultCert,
        prev: Option<&Self>,
    ) -> Result<Self> {
        let mtls_cert_ids: HashSet<&str> = bindings
            .iter()
            .filter_map(|b| match b {
                DomainBinding::Mtls { cert_id, .. } => Some(cert_id.as_str()),
                DomainBinding::Plain { .. } => None,
            })
            .collect();

        let mut cert_contexts = HashMap::with_capacity(cert_materials.len());
        let mut mtls_materials: HashMap<&str, CertMaterial<'_>> =
            HashMap::with_capacity(mtls_cert_ids.len());
        for (c, fp, material) in cert_materials {
            let reused = prev.and_then(|p| {
                (p.cert_fingerprints.get(&c.id) == Some(&fp))
                    .then(|| p.cert_contexts.get(&c.id).cloned())
                    .flatten()
            });
            if let Some(ctx) = reused {
                cert_contexts.insert(c.id.clone(), ctx);
            } else {
                let (cert_bytes, key_bytes) = material.as_slices();
                let ctx = build_ssl_context_from_pem(&c.id, cert_bytes, key_bytes, None)?;
                cert_contexts.insert(c.id.clone(), ctx);
                info!("已成功加载并缓存证书: {}", c.id);
            }
            if mtls_cert_ids.contains(c.id.as_str()) {
                mtls_materials.insert(c.id.as_str(), material);
            }
        }

        let mut wildcard_cert_by_pattern = HashMap::new();
        let mut exact_cert_by_lower_domain = HashMap::new();
        let mut mtls_forward_exact_hosts = HashSet::new();
        let mut mtls_forward_wildcards = Vec::new();
        let mut mtls_fingerprints = HashMap::new();
        for binding in bindings {
            let (host, context_key) = match binding {
                DomainBinding::Plain { host, cert_id } => (host, cert_id),
                DomainBinding::Mtls {
                    host,
                    cert_id,
                    mtls,
                } => {
                    let ctx = Self::build_or_reuse_mtls_ctx(
                        &host,
                        &cert_id,
                        &mtls,
                        &mtls_materials,
                        prev,
                    )?;
                    cert_contexts.insert(mtls.context_key.clone(), ctx);
                    mtls_fingerprints.insert(mtls.context_key.clone(), mtls.fingerprint);
                    if mtls.forward_headers {
                        if host.contains('*') {
                            mtls_forward_wildcards.push(host.clone());
                        } else {
                            mtls_forward_exact_hosts.insert(host.clone());
                        }
                    }
                    (host, mtls.context_key)
                }
            };
            if host.contains('*') {
                wildcard_cert_by_pattern.insert(host, context_key);
            } else {
                exact_cert_by_lower_domain.insert(host, context_key);
            }
        }

        let default_context = Self::build_or_reuse_default_ctx(&default_prepared, prev)?;
        Ok(Self {
            wildcard_cert_by_pattern,
            exact_cert_by_lower_domain,
            mtls_forward_exact_hosts,
            mtls_forward_wildcards,
            cert_contexts,
            cert_fingerprints,
            mtls_fingerprints,
            default_cert_fingerprint: default_prepared.fingerprint,
            default_context,
        })
    }

    fn build_or_reuse_mtls_ctx(
        host: &str,
        cert_id: &str,
        mtls: &ResolvedDomainMtls,
        mtls_materials: &HashMap<&str, CertMaterial<'_>>,
        prev: Option<&Self>,
    ) -> Result<SslContext> {
        if let Some(reused) = prev.and_then(|p| {
            (p.mtls_fingerprints.get(&mtls.context_key) == Some(&mtls.fingerprint))
                .then(|| p.cert_contexts.get(&mtls.context_key).cloned())
                .flatten()
        }) {
            return Ok(reused);
        }
        let material = mtls_materials
            .get(cert_id)
            .with_context(|| format!("缺少域名 [{host}] 的证书材料 [{cert_id}]"))?;
        let (cert_bytes, key_bytes) = material.as_slices();
        let label = format!("{host} (mTLS)");
        let ctx = build_ssl_context_from_pem(
            &label,
            cert_bytes,
            key_bytes,
            Some(ClientAuthSpec {
                mode: mtls.mode,
                ca_bytes: &mtls.ca_bytes,
                verify_depth: mtls.verify_depth,
            }),
        )?;
        info!(
            "已为域名 [{}] 加载并缓存 mTLS 证书上下文 [mode={:?}]",
            host, mtls.mode
        );
        Ok(ctx)
    }

    fn build_or_reuse_default_ctx(
        prepared: &PreparedDefaultCert,
        prev: Option<&Self>,
    ) -> Result<Option<SslContext>> {
        let Some((cert_bytes, key_bytes)) = prepared.bytes.as_ref() else {
            return Ok(None);
        };
        if let Some(reused) = prev.and_then(|p| {
            (p.default_cert_fingerprint == prepared.fingerprint)
                .then(|| p.default_context.clone())
                .flatten()
        }) {
            return Ok(Some(reused));
        }
        let ctx = build_ssl_context_from_pem("default", cert_bytes, key_bytes, None)?;
        info!("已成功加载并缓存默认证书");
        Ok(Some(ctx))
    }

    /// 判断目标 Host/SNI 是否配置了域名级 mTLS 客户端证书头透传。
    pub fn should_forward_client_cert_headers(&self, host: &str) -> bool {
        if self.mtls_forward_exact_hosts.is_empty() && self.mtls_forward_wildcards.is_empty() {
            return false;
        }
        let host = host.split(':').next().unwrap_or(host);
        let mut lower_buf = [0u8; 255];
        let lower = ascii_lowercase_stack(host, &mut lower_buf);
        if self.mtls_forward_exact_hosts.contains(lower.as_ref()) {
            return true;
        }
        self.mtls_forward_wildcards
            .iter()
            .any(|pattern| galax_model::matches_wildcard_suffix(pattern, host))
    }

    /// 根据请求的 SNI 域名动态查找匹配的 `SslContext`，支持精确与最长后缀通配符匹配。
    pub fn find_context(&self, servername: &str) -> Option<&SslContext> {
        let mut lower_buf = [0u8; 255];
        let lower = ascii_lowercase_stack(servername, &mut lower_buf);
        if let Some(cert_id) = self.exact_cert_by_lower_domain.get(lower.as_ref())
            && let Some(ctx) = self.cert_contexts.get(cert_id)
        {
            return Some(ctx);
        }

        let mut best: Option<(usize, &String)> = None;
        for (pattern, cert_id) in &self.wildcard_cert_by_pattern {
            if galax_model::matches_wildcard_suffix(pattern, servername) {
                let specificity = pattern.len();
                if best.map(|(s, _)| specificity > s).unwrap_or(true) {
                    best = Some((specificity, cert_id));
                }
            }
        }
        best.and_then(|(_, cert_id)| self.cert_contexts.get(cert_id))
    }
}

/// 实现 Pingora 的 TLS 握手回调，动态为匹配到 SNI 域名的连接切换证书上下文。
pub struct GatewayTlsAcceptor {
    state: Arc<ArcSwap<GatewayGeneration>>,
}

impl GatewayTlsAcceptor {
    /// 构造读取指定网关运行时快照的 TLS 回调。
    pub(crate) fn new(state: Arc<ArcSwap<GatewayGeneration>>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl TlsAccept for GatewayTlsAcceptor {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        let name = ssl.servername(NameType::HOST_NAME);
        debug!("TLS 握手 SNI 域名为: {:?}", name);

        let current_state = self.state.load();
        let ctx = name.and_then(|n| current_state.tls_cert_manager().find_context(n));
        let mut matched = false;
        if let Some(ctx) = ctx {
            if let Some(n) = name {
                debug!("成功匹配域名 [{}] 并切换 TLS 证书上下文", n);
            }
            if let Err(e) = ssl.set_ssl_context(ctx) {
                error!("动态切换 TLS 证书上下文失败: {:?}", e);
            } else {
                matched = true;
            }
        }

        if !matched && let Some(default_ctx) = &current_state.tls_cert_manager().default_context {
            debug!("使用默认证书上下文进行 TLS 握手兜底");
            if let Err(e) = ssl.set_ssl_context(default_ctx) {
                error!("动态切换默认证书上下文失败: {:?}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::{ClientAuthMode, DomainClientAuthConfig, SecretString};
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::{X509, X509NameBuilder};

    fn generate_self_signed_pem(cn: &str) -> (Vec<u8>, Vec<u8>) {
        let rsa = Rsa::generate(2048).expect("生成测试 RSA 密钥失败");
        let pkey = PKey::from_rsa(rsa).expect("构建 PKey 失败");
        let mut name = X509NameBuilder::new().expect("创建 X509NameBuilder 失败");
        name.append_entry_by_text("CN", cn).expect("写入 CN 失败");
        let name = name.build();
        let mut builder = X509::builder().expect("创建 X509 builder 失败");
        builder.set_version(2).expect("设置版本失败");
        builder.set_subject_name(&name).expect("设置主体失败");
        builder.set_issuer_name(&name).expect("设置签发者失败");
        builder.set_pubkey(&pkey).expect("设置公钥失败");
        let not_before = Asn1Time::days_from_now(0).expect("构造生效时间失败");
        let not_after = Asn1Time::days_from_now(1).expect("构造过期时间失败");
        builder
            .set_not_before(&not_before)
            .expect("设置生效时间失败");
        builder.set_not_after(&not_after).expect("设置过期时间失败");
        builder
            .sign(&pkey, MessageDigest::sha256())
            .expect("签发测试证书失败");
        let cert = builder.build();
        (
            cert.to_pem().expect("导出证书 PEM 失败"),
            pkey.private_key_to_pem_pkcs8().expect("导出私钥 PEM 失败"),
        )
    }

    #[test]
    fn file_mode_certificate_detects_in_place_rotation_via_content_fingerprint() {
        let dir =
            std::env::temp_dir().join(format!("galax-tls-rotate-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("创建临时证书目录失败");
        let cert_path = dir.join("tls.crt");
        let key_path = dir.join("tls.key");

        let (cert_v1, key_v1) = generate_self_signed_pem("v1.example.com");
        fs::write(&cert_path, &cert_v1).expect("写入 v1 证书失败");
        fs::write(&key_path, &key_v1).expect("写入 v1 私钥失败");

        let certs = vec![CertificateConfig {
            id: "cert-1".to_string(),
            cert: cert_path.to_string_lossy().into_owned(),
            key: SecretString::from(key_path.to_string_lossy().into_owned()),
        }];
        let domains = vec![DomainConfig {
            host: "api.example.com".to_string(),
            certificate_id: Some("cert-1".to_string()),
            https_mode: Default::default(),
            client_auth: None,
        }];

        let mgr_v1 = TlsCertificateManager::new(&certs, &domains, None).expect("首次加载证书失败");
        assert!(
            mgr_v1
                .reconcile(&certs, &domains, None)
                .expect("无变更 reconcile 失败")
                .is_none()
        );

        let (cert_v2, key_v2) = generate_self_signed_pem("v2.example.com");
        fs::write(&cert_path, &cert_v2).expect("覆盖写入 v2 证书失败");
        fs::write(&key_path, &key_v2).expect("覆盖写入 v2 私钥失败");

        let mgr_v2 = mgr_v1
            .reconcile(&certs, &domains, None)
            .expect("原地轮换后 reconcile 失败")
            .expect("路径未变但文件内容轮换后，reconcile 必须返回 Some(新管理器)");
        assert!(
            mgr_v2
                .reconcile(&certs, &domains, None)
                .expect("二次 reconcile 失败")
                .is_none()
        );
        assert_ne!(
            mgr_v1.cert_fingerprints.get("cert-1"),
            mgr_v2.cert_fingerprints.get("cert-1")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_domain_mtls_builds_context_and_tracks_ca_rotation() {
        let dir = std::env::temp_dir().join(format!("galax-mtls-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("创建临时目录失败");
        let (srv_cert, srv_key) = generate_self_signed_pem("mtls.example.com");
        let (ca_v1, _) = generate_self_signed_pem("client-ca-v1");
        let (ca_v2, _) = generate_self_signed_pem("client-ca-v2");
        let ca_path = dir.join("client-ca.crt");
        fs::write(&ca_path, &ca_v1).expect("写入 CA v1 失败");

        let certs = vec![CertificateConfig {
            id: "srv".to_string(),
            cert: String::from_utf8(srv_cert).expect("UTF-8 证书"),
            key: SecretString::from(String::from_utf8(srv_key).expect("UTF-8 私钥")),
        }];
        let domains = vec![
            DomainConfig {
                host: "mtls.example.com".to_string(),
                certificate_id: Some("srv".to_string()),
                https_mode: Default::default(),
                client_auth: Some(DomainClientAuthConfig {
                    mode: ClientAuthMode::Required,
                    ca_cert: Some(ca_path.to_string_lossy().into_owned()),
                    verify_depth: Some(2),
                    forward_headers: true,
                }),
            },
            DomainConfig {
                host: "plain.example.com".to_string(),
                certificate_id: Some("srv".to_string()),
                https_mode: Default::default(),
                client_auth: None,
            },
        ];

        let mgr = TlsCertificateManager::new(&certs, &domains, None).expect("构建 mTLS 上下文失败");
        assert!(mgr.find_context("mtls.example.com").is_some());
        assert!(mgr.find_context("plain.example.com").is_some());
        assert!(mgr.should_forward_client_cert_headers("mtls.example.com:8443"));
        assert!(!mgr.should_forward_client_cert_headers("plain.example.com"));
        assert!(
            mgr.reconcile(&certs, &domains, None)
                .expect("无变更 reconcile 失败")
                .is_none()
        );

        fs::write(&ca_path, &ca_v2).expect("覆盖写入 CA v2 失败");
        let rebuilt = mgr
            .reconcile(&certs, &domains, None)
            .expect("CA 轮换后 reconcile 失败")
            .expect("CA 轮换后必须重建 mTLS 上下文");
        assert!(
            rebuilt
                .reconcile(&certs, &domains, None)
                .expect("重建后 reconcile 失败")
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
