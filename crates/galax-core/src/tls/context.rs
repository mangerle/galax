//! TLS 证书/私钥/CA PEM 读取、内容指纹计算与 OpenSSL `SslContext` 构建辅助。

use std::borrow::Cow;
use std::fs;

use anyhow::{Context, Result};
use openssl::pkey::PKey;
use openssl::ssl::{SslAcceptor, SslContext, SslMethod, SslVerifyMode};
use openssl::x509::X509;
use openssl::x509::store::X509StoreBuilder;
use sha2::{Digest, Sha256};

use galax_model::{CertificateConfig, ClientAuthMode, DomainClientAuthConfig, DomainConfig};

/// 证书链与私钥内容的 SHA-256 指纹（用于热重载增量比对）。
///
/// # 设计原理（Why）
/// 1. 路径模式证书（如 cert-manager 原地覆盖 `.pem`）路径字符串不变但文件内容变化，
///    仅比对字符串会导致增量热重载失效；改为内容指纹后可精确感知磁盘原地轮换；
/// 2. 内存中仅保留 32 字节不可逆摘要，不再常驻保存私钥明文副本，缩小敏感凭据暴露面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CertFingerprint([u8; 32]);

/// 单次解析后的证书与私钥原始 PEM 字节（用于消除“先算哈希再读文件”的 TOCTOU 窗口）。
pub(super) enum CertMaterial<'a> {
    Borrowed { cert: &'a [u8], key: &'a [u8] },
    Owned { cert: Vec<u8>, key: Vec<u8> },
}

impl CertMaterial<'_> {
    pub(super) fn as_slices(&self) -> (&[u8], &[u8]) {
        match self {
            Self::Borrowed { cert, key } => (cert, key),
            Self::Owned { cert, key } => (cert.as_slice(), key.as_slice()),
        }
    }

    pub(super) fn fingerprint(&self) -> CertFingerprint {
        let (cert, key) = self.as_slices();
        compute_cert_fingerprint(cert, key)
    }
}

/// mTLS 域名构建上下文参数（用于构建带客户端 CA 校验的 `SslContext`）。
pub(super) struct ClientAuthSpec<'a> {
    pub(super) mode: ClientAuthMode,
    pub(super) ca_bytes: &'a [u8],
    pub(super) verify_depth: Option<u32>,
}

/// 基于证书与私钥原始字节计算带长度分隔的 SHA-256 指纹，防止拼接歧义碰撞。
pub(super) fn compute_cert_fingerprint(cert_bytes: &[u8], key_bytes: &[u8]) -> CertFingerprint {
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

/// 计算域名级 mTLS 配置的指纹（绑定服务端证书指纹 + 客户端 CA 内容指纹 + 校验模式与深度）。
pub(super) fn compute_mtls_fingerprint(
    cert_fp: CertFingerprint,
    ca_bytes: &[u8],
    mode: ClientAuthMode,
    verify_depth: Option<u32>,
) -> CertFingerprint {
    let mut hasher = Sha256::new();
    hasher.update(cert_fp.0);
    hasher.update((ca_bytes.len() as u64).to_le_bytes());
    hasher.update(ca_bytes);
    let mode_tag: u8 = match mode {
        ClientAuthMode::None => 0,
        ClientAuthMode::Optional => 1,
        ClientAuthMode::Required => 2,
    };
    hasher.update([mode_tag]);
    hasher.update(verify_depth.unwrap_or(u32::MAX).to_le_bytes());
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
pub(super) fn load_cert_material<'a>(c: &'a CertificateConfig) -> Result<CertMaterial<'a>> {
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

/// 加载客户端 CA PEM 字节（支持内联 PEM 与磁盘文件路径）。
pub(super) fn load_ca_bytes(host: &str, ca_cert: &str) -> Result<Vec<u8>> {
    if ca_cert.trim().starts_with("-----BEGIN") {
        return Ok(ca_cert.as_bytes().to_vec());
    }
    fs::read(ca_cert).with_context(|| format!("读取域名 [{host}] 客户端 CA 证书 [{ca_cert}] 失败"))
}

/// 从已读取的 PEM 字节构建并校验 OpenSSL `SslContext`（符合 Mozilla Intermediate 安全基线，可选开启域名级 mTLS）。
pub(super) fn build_ssl_context_from_pem(
    label: &str,
    cert_bytes: &[u8],
    key_bytes: &[u8],
    client_auth: Option<ClientAuthSpec<'_>>,
) -> Result<SslContext> {
    let mut acceptor =
        SslAcceptor::mozilla_intermediate(SslMethod::tls()).context("构建 SslAcceptor 失败")?;
    apply_server_credentials(&mut acceptor, label, cert_bytes, key_bytes)?;
    if let Some(auth) = client_auth
        && auth.mode != ClientAuthMode::None
    {
        apply_client_auth(&mut acceptor, label, auth)?;
    }
    Ok(acceptor.build().into_context())
}

fn apply_server_credentials(
    acceptor: &mut openssl::ssl::SslAcceptorBuilder,
    label: &str,
    cert_bytes: &[u8],
    key_bytes: &[u8],
) -> Result<()> {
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
    Ok(())
}

fn apply_client_auth(
    acceptor: &mut openssl::ssl::SslAcceptorBuilder,
    label: &str,
    auth: ClientAuthSpec<'_>,
) -> Result<()> {
    let ca_certs = X509::stack_from_pem(auth.ca_bytes)
        .with_context(|| format!("解析 [{label}] 客户端 CA 证书链失败"))?;
    if ca_certs.is_empty() {
        anyhow::bail!("[{label}] 客户端 CA 证书链为空");
    }
    let mut store_builder = X509StoreBuilder::new().context("创建 X509StoreBuilder 失败")?;
    for ca in ca_certs {
        store_builder
            .add_cert(ca)
            .with_context(|| format!("添加 [{label}] 客户端 CA 证书到信任库失败"))?;
    }
    acceptor
        .set_verify_cert_store(store_builder.build())
        .with_context(|| format!("设置 [{label}] 客户端 CA 信任库失败"))?;
    let verify_mode = match auth.mode {
        ClientAuthMode::Required => SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
        ClientAuthMode::Optional => SslVerifyMode::PEER,
        ClientAuthMode::None => SslVerifyMode::NONE,
    };
    acceptor.set_verify(verify_mode);
    if let Some(depth) = auth.verify_depth {
        acceptor.set_verify_depth(depth);
    }
    Ok(())
}

pub(super) fn mtls_context_key(cert_id: &str, normalized_host: &str) -> String {
    format!("{cert_id}#mtls:{normalized_host}")
}

pub(super) fn active_client_auth(d: &DomainConfig) -> Option<&DomainClientAuthConfig> {
    d.client_auth
        .as_ref()
        .filter(|auth| auth.mode != ClientAuthMode::None)
}

/// 在栈缓冲上执行 ASCII 小写化，零堆分配。
///
/// SNI 域名（及 DNS 名称）仅含 ASCII 字符，输入超过 255 字节栈缓冲时回退堆分配。
pub(super) fn ascii_lowercase_stack<'a>(s: &str, buf: &'a mut [u8; 255]) -> Cow<'a, str> {
    if s.len() > buf.len() {
        return Cow::Owned(s.to_ascii_lowercase());
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    Cow::Borrowed(std::str::from_utf8(&buf[..bytes.len()]).expect("ASCII 小写化保持 UTF-8 有效"))
}
