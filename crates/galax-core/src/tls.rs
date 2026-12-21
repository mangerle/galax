use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use log::{debug, error, info};
use openssl::pkey::PKey;
use openssl::ssl::{NameType, SslAcceptor, SslContext, SslMethod};
use openssl::x509::X509;
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;
use sha2::{Digest, Sha256};

use crate::engine::GatewayGeneration;
use galax_model::{CertificateConfig, DomainConfig};

/// 证书链与私钥内容的 SHA-256 指纹（用于热重载增量比对）。
///
/// # 设计原理（Why）
/// 1. 路径模式证书（如 cert-manager 原地覆盖 `.pem`）路径字符串不变但文件内容变化，
///    仅比对字符串会导致增量热重载失效；改为内容指纹后可精确感知磁盘原地轮换；
/// 2. 内存中仅保留 32 字节不可逆摘要，不再常驻保存私钥明文副本，缩小敏感凭据暴露面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CertFingerprint([u8; 32]);

/// 单次解析后的证书与私钥原始 PEM 字节（用于消除“先算哈希再读文件”的 TOCTOU 窗口）。
enum CertMaterial<'a> {
    Borrowed { cert: &'a [u8], key: &'a [u8] },
    Owned { cert: Vec<u8>, key: Vec<u8> },
}

impl CertMaterial<'_> {
    fn as_slices(&self) -> (&[u8], &[u8]) {
        match self {
            Self::Borrowed { cert, key } => (cert, key),
            Self::Owned { cert, key } => (cert.as_slice(), key.as_slice()),
        }
    }

    fn fingerprint(&self) -> CertFingerprint {
        let (cert, key) = self.as_slices();
        compute_cert_fingerprint(cert, key)
    }
}

/// 基于证书与私钥原始字节计算带长度分隔的 SHA-256 指纹，防止拼接歧义碰撞。
fn compute_cert_fingerprint(cert_bytes: &[u8], key_bytes: &[u8]) -> CertFingerprint {
    let mut hasher = Sha256::new();
    hasher.update((cert_bytes.len() as u64).to_le_bytes());
    hasher.update(cert_bytes);
    hasher.update((key_bytes.len() as u64).to_le_bytes());
    hasher.update(key_bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    CertFingerprint(out)
}

/// 判断证书配置是否为内联 PEM 文本（而非磁盘文件路径）。
fn is_inline_pem(cert: &str, key: &str) -> bool {
    cert.trim().starts_with("-----BEGIN") || key.trim().starts_with("-----BEGIN")
}

/// 加载证书配置对应的原始 PEM 字节：内联模式零拷贝借用，文件路径模式单次读取磁盘避免 TOCTOU。
fn load_cert_material<'a>(c: &'a CertificateConfig) -> Result<CertMaterial<'a>> {
    let key_raw = c.key.expose_secret();
    if is_inline_pem(&c.cert, key_raw) {
        return Ok(CertMaterial::Borrowed {
            cert: c.cert.as_bytes(),
            key: key_raw.as_bytes(),
        });
    }
    let cert = fs::read(&c.cert).with_context(|| format!("读取证书链文件 [{}] 失败", c.cert))?;
    let key = fs::read(key_raw).with_context(|| format!("读取证书 [{}] 的私钥文件失败", c.id))?;
    Ok(CertMaterial::Owned { cert, key })
}

/// 从已读取的 PEM 字节构建并校验 OpenSSL `SslContext`（符合 Mozilla Intermediate 安全基线）。
fn build_ssl_context_from_pem(
    label: &str,
    cert_bytes: &[u8],
    key_bytes: &[u8],
) -> Result<SslContext> {
    let mut acceptor =
        SslAcceptor::mozilla_intermediate(SslMethod::tls()).context("构建 SslAcceptor 失败")?;
    let certs =
        X509::stack_from_pem(cert_bytes).with_context(|| format!("解析证书链 [{label}] 失败"))?;
    let leaf_cert = certs
        .first()
        .with_context(|| format!("证书 [{label}] 的证书链为空"))?;
    acceptor
        .set_certificate(leaf_cert)
        .with_context(|| format!("设置证书 [{label}] 失败"))?;
    for extra_cert in certs.iter().skip(1) {
        acceptor
            .add_extra_chain_cert(extra_cert.clone())
            .with_context(|| format!("添加证书 [{label}] 的中间证书失败"))?;
    }
    let pkey = PKey::private_key_from_pem(key_bytes)
        .with_context(|| format!("解析私钥 [{label}] 失败"))?;
    acceptor
        .set_private_key(&pkey)
        .with_context(|| format!("设置私钥 [{label}] 失败"))?;
    acceptor
        .check_private_key()
        .with_context(|| format!("证书 [{label}] 的私钥与证书链不匹配"))?;
    Ok(acceptor.build().into_context())
}

/// 证书上下文管理器，负责域名与 SSL 证书上下文的映射管理。
pub struct TlsCertificateManager {
    // 通配符条目(含 *)→ 证书 ID 映射。精确域名**不**进本表:精确匹配走
    // exact_cert_by_lower_domain 的 O(1) 直查,握手路径的全表迭代只遍历
    // 通配符条目(通常个位数)——旧实现把全部域名(含精确)都放进迭代表,
    // 域名上千时每次 TLS 握手 O(D) 扫描。
    wildcard_cert_by_pattern: HashMap<String, String>,
    // 小写化 key 的精确匹配索引:domain.to_ascii_lowercase() -> cert_id。
    // 精确匹配 O(1) 直查(旧实现每握手全表 O(D) 迭代 eq_ignore_ascii_case)。
    exact_cert_by_lower_domain: HashMap<String, String>,
    // 证书 ID 与底层已预构建的 SslContext 的映射关系，避免每次握手都重新加载证书文件
    cert_contexts: HashMap<String, SslContext>,
    // 证书 ID -> 证书与私钥内容的 SHA-256 指纹（用于热重载精准增量复用，不常驻明文私钥）
    cert_fingerprints: HashMap<String, CertFingerprint>,
    // 默认证书内容 SHA-256 指纹快照，用于原地轮换检测与复用 default_context
    default_cert_fingerprint: Option<CertFingerprint>,
    // 默认证书的 SslContext，作为客户端未提供 SNI 或 SNI 匹配失败时的兜底证书
    pub default_context: Option<SslContext>,
}

impl TlsCertificateManager {
    /// 从证书与域名配置构建证书管理器，在这个阶段进行证书文件的解析与加载。
    /// 任何证书加载错误均在此暴露，避免在运行时握手期间报错。
    pub fn new(
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
    ) -> Result<Self> {
        Self::build_with_prev(certificates, domains, default_cert_paths, None)
    }

    /// 快速判断当前证书管理器的证书与域名绑定是否与目标配置完全一致。
    ///
    /// 用于在仅 ACME HTTP-01 挑战令牌轮换时跳过 `rebuild_incremental`，避免无谓重建证书表。
    pub fn matches_config(
        &self,
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
    ) -> bool {
        if self.cert_fingerprints.len() != certificates.len() {
            return false;
        }
        for c in certificates {
            let Ok(material) = load_cert_material(c) else {
                return false;
            };
            let fingerprint = material.fingerprint();
            if self.cert_fingerprints.get(&c.id) != Some(&fingerprint) {
                return false;
            }
        }
        let mut expected_exact = 0usize;
        let mut expected_wildcard = 0usize;
        for d in domains {
            let Some(cert_id) = &d.certificate_id else {
                continue;
            };
            let host = d.host.trim().to_ascii_lowercase();
            if host.contains('*') {
                if self.wildcard_cert_by_pattern.get(&host) != Some(cert_id) {
                    return false;
                }
                expected_wildcard += 1;
            } else {
                if self.exact_cert_by_lower_domain.get(&host) != Some(cert_id) {
                    return false;
                }
                expected_exact += 1;
            }
        }
        expected_exact == self.exact_cert_by_lower_domain.len()
            && expected_wildcard == self.wildcard_cert_by_pattern.len()
    }

    /// 增量重建证书管理器：仅对新增或 `cert`/`key` 内容变更的证书执行 OpenSSL 解析，
    /// 未变更证书与默认证书直接克隆复用旧 `SslContext`（仅递增底层引用计数）。
    pub fn rebuild_incremental(
        &self,
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
    ) -> Result<Self> {
        Self::build_with_prev(certificates, domains, default_cert_paths, Some(self))
    }

    fn build_with_prev(
        certificates: &[CertificateConfig],
        domains: &[DomainConfig],
        default_cert_paths: Option<(&str, &str)>,
        prev: Option<&Self>,
    ) -> Result<Self> {
        let mut wildcard_cert_by_pattern = HashMap::new();
        let mut exact_cert_by_lower_domain = HashMap::new();
        for d in domains {
            if let Some(cert_id) = &d.certificate_id {
                let normalized_host = d.host.trim().to_ascii_lowercase();
                if normalized_host.contains('*') {
                    // 通配符条目进独立表:握手路径的全表迭代只遍历它(通常个位数)
                    wildcard_cert_by_pattern.insert(normalized_host, cert_id.clone());
                } else {
                    // 精确域名走小写化索引 O(1) 直查,不进迭代表
                    exact_cert_by_lower_domain.insert(normalized_host, cert_id.clone());
                }
            }
        }

        let mut cert_contexts = HashMap::with_capacity(certificates.len());
        let mut cert_fingerprints = HashMap::with_capacity(certificates.len());
        for c in certificates {
            let material = load_cert_material(c)?;
            let fingerprint = material.fingerprint();
            if let Some(prev_mgr) = prev
                && prev_mgr.cert_fingerprints.get(&c.id) == Some(&fingerprint)
                && let Some(reused_ctx) = prev_mgr.cert_contexts.get(&c.id)
            {
                cert_contexts.insert(c.id.clone(), reused_ctx.clone());
                cert_fingerprints.insert(c.id.clone(), fingerprint);
                continue;
            }

            let (cert_bytes, key_bytes) = material.as_slices();
            let ctx = build_ssl_context_from_pem(&c.id, cert_bytes, key_bytes)?;
            cert_contexts.insert(c.id.clone(), ctx);
            cert_fingerprints.insert(c.id.clone(), fingerprint);
            info!("已成功加载并缓存证书: {}", c.id);
        }

        let (default_cert_fingerprint, default_context) = if let Some((cert_path, key_path)) =
            default_cert_paths
            && !cert_path.is_empty()
            && !key_path.is_empty()
        {
            let cert_bytes = fs::read(cert_path)
                .with_context(|| format!("读取默认证书链文件 [{cert_path}] 失败"))?;
            let key_bytes = fs::read(key_path)
                .with_context(|| format!("读取默认私钥文件 [{key_path}] 失败"))?;
            let fingerprint = compute_cert_fingerprint(&cert_bytes, &key_bytes);
            if let Some(prev_mgr) = prev
                && prev_mgr.default_cert_fingerprint == Some(fingerprint)
                && let Some(reused_default) = prev_mgr.default_context.clone()
            {
                (Some(fingerprint), Some(reused_default))
            } else {
                let ctx = build_ssl_context_from_pem("default", &cert_bytes, &key_bytes)?;
                info!("已成功加载并缓存默认证书");
                (Some(fingerprint), Some(ctx))
            }
        } else {
            (None, None)
        };

        Ok(Self {
            wildcard_cert_by_pattern,
            exact_cert_by_lower_domain,
            cert_contexts,
            cert_fingerprints,
            default_cert_fingerprint,
            default_context,
        })
    }

    /// 根据请求的 SNI 域名动态查找匹配的 SslContext，支持精确域名与通配符域名匹配。
    pub fn find_context(&self, servername: &str) -> Option<&SslContext> {
        // 1. 精确匹配:小写化 key 直查 O(1)(DNS 域名大小写不敏感:配置
        //    Example.com、客户端 SNI example.com 必须命中同一证书)。
        //    小写化在 255 字节栈缓冲上完成(SNI 域名上限 253 字节),零堆分配;
        //    旧实现 to_ascii_lowercase 每次握手分配一次 String。
        let mut lower_buf = [0u8; 255];
        let lower = ascii_lowercase_stack(servername, &mut lower_buf);
        if let Some(cert_id) = self.exact_cert_by_lower_domain.get(lower.as_ref())
            && let Some(ctx) = self.cert_contexts.get(cert_id)
        {
            return Some(ctx);
        }

        // 2. 通配符域名匹配 (例如 `*.example.com` 匹配 `api.example.com`)
        // 大小写不敏感(DNS 规范) + 点号边界(防 notexample.com 误命中 *.example.com)。
        // 多个通配符同时命中时取后缀最长(最具体)者,消除 HashMap 迭代顺序不确定性
        // (如 *.example.com 与 *.sub.example.com 并存时,api.sub.example.com 应稳定选后者)。
        // 只遍历通配符条目表:精确域名已在步骤 1 的 O(1) 直查中覆盖。
        let mut best: Option<(usize, &String)> = None;
        for (pattern, cert_id) in &self.wildcard_cert_by_pattern {
            if galax_model::matches_wildcard_suffix(pattern, servername) {
                let specificity = pattern.len();
                if best.map(|(s, _)| specificity > s).unwrap_or(true) {
                    best = Some((specificity, cert_id));
                }
            }
        }
        if let Some((_, cert_id)) = best
            && let Some(ctx) = self.cert_contexts.get(cert_id)
        {
            return Some(ctx);
        }

        None
    }
}

/// 在栈缓冲上执行 ASCII 小写化,零堆分配。
///
/// SNI 域名(及 DNS 名称)仅含 ASCII 字符,`to_ascii_lowercase` 对非 ASCII
/// 字节原样透传,UTF-8 有效性保持不变。输入超过栈缓冲(255 字节,SNI 域名
/// 上限 253 字节,此分支正常不可达)时回退 `to_ascii_lowercase` 的堆分配。
fn ascii_lowercase_stack<'a>(s: &str, buf: &'a mut [u8; 255]) -> std::borrow::Cow<'a, str> {
    if s.len() > buf.len() {
        return std::borrow::Cow::Owned(s.to_ascii_lowercase());
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    // to_ascii_lowercase 仅变换 ASCII 字节,非 ASCII 字节透传,UTF-8 有效性不变
    std::borrow::Cow::Borrowed(
        std::str::from_utf8(&buf[..bytes.len()]).expect("ASCII 小写化保持 UTF-8 有效"),
    )
}

/// 实现 Pingora 的 TLS 握手回调，动态为匹配到 SNI 域名的连接切换证书上下文。
pub struct GatewayTlsAcceptor {
    // 共享网关核心状态引用，以便每次握手时都能检索最新原子替换的证书缓存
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
        // 1. 提取 ClientHello SNI:保持借用零拷贝(回调内不跨 await,无需 owned
        //    字符串)。与 set_ssl_context 的 &mut 借用冲突通过 NLL 化解——
        //    先只读借用 ssl 完成上下文查找,最后一次使用 name 后再可变借用。
        let name = ssl.servername(NameType::HOST_NAME);
        debug!("TLS 握手 SNI 域名为: {:?}", name);

        let current_state = self.state.load();

        // ctx 提取完成后,name 的不可变借用仍存活(域名字符串指向 ssl 内部),
        // 不能再跨 set_ssl_context 的 &mut 借用引用它——成功日志在可变借用前
        // 打完;set_ssl_context 失败是罕见路径(上下文不匹配),失败日志省略
        // 域名(前一行 debug 已记录,可关联排查)。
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

        // 2. 如果 SNI 匹配失败或者无 SNI，回落到默认的 fallback 证书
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
    use galax_model::SecretString;
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::X509NameBuilder;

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
        }];

        let mgr_v1 = TlsCertificateManager::new(&certs, &domains, None).expect("首次加载证书失败");
        assert!(mgr_v1.matches_config(&certs, &domains));

        // 模拟 cert-manager 在磁盘上原地覆盖同一路径的证书与私钥文件
        let (cert_v2, key_v2) = generate_self_signed_pem("v2.example.com");
        fs::write(&cert_path, &cert_v2).expect("覆盖写入 v2 证书失败");
        fs::write(&key_path, &key_v2).expect("覆盖写入 v2 私钥失败");

        assert!(
            !mgr_v1.matches_config(&certs, &domains),
            "路径未变但文件内容轮换后，matches_config 必须返回 false"
        );
        let mgr_v2 = mgr_v1
            .rebuild_incremental(&certs, &domains, None)
            .expect("原地轮换后增量重建证书失败");
        assert!(mgr_v2.matches_config(&certs, &domains));
        assert_ne!(
            mgr_v1.cert_fingerprints.get("cert-1"),
            mgr_v2.cert_fingerprints.get("cert-1")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
