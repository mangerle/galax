use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use log::{debug, error, info};
use openssl::ssl::{NameType, SslAcceptor, SslContext, SslMethod};
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;
use std::collections::HashMap;
use std::sync::Arc;

use crate::engine::GatewayGeneration;
use galax_model::{CertificateConfig, DomainConfig, SecretString};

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
    // 证书 ID -> 证书原始内容配置，用于热更新时增量比对复用未变更的 SslContext
    cert_configs: HashMap<String, (String, SecretString)>,
    // 默认证书路径快照，用于复用 default_context
    default_cert_paths: Option<(String, String)>,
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
        if self.cert_configs.len() != certificates.len() {
            return false;
        }
        for c in certificates {
            match self.cert_configs.get(&c.id) {
                Some((cert, key)) if *cert == c.cert && *key == c.key => {}
                _ => return false,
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
        let mut cert_configs = HashMap::with_capacity(certificates.len());
        for c in certificates {
            let key_pair = (c.cert.clone(), c.key.clone());
            if let Some(prev_mgr) = prev
                && prev_mgr.cert_configs.get(&c.id) == Some(&key_pair)
                && let Some(reused_ctx) = prev_mgr.cert_contexts.get(&c.id)
            {
                cert_contexts.insert(c.id.clone(), reused_ctx.clone());
                cert_configs.insert(c.id.clone(), key_pair);
                continue;
            }
            // 采用与 Pingora 内部对齐的 Mozilla Intermediate 安全基线标准配置 SSL 选项
            let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls())
                .context("构建 SslAcceptor 失败")?;

            let key_raw = c.key.expose_secret();
            let is_pem =
                c.cert.trim().starts_with("-----BEGIN") || key_raw.trim().starts_with("-----BEGIN");

            if is_pem {
                // 1. 从 PEM 内存字节解析证书链，支持包含中间证书的链式证书
                let certs = openssl::x509::X509::stack_from_pem(c.cert.as_bytes())
                    .with_context(|| format!("从内存解析证书链 [{}] 失败", c.id))?;

                let leaf_cert = certs
                    .first()
                    .with_context(|| format!("证书 [{}] 的证书链为空", c.id))?;

                acceptor
                    .set_certificate(leaf_cert)
                    .with_context(|| format!("设置证书 [{}] 失败", c.id))?;

                // 将剩余的中间证书加入到 acceptor 链中
                for extra_cert in certs.iter().skip(1) {
                    acceptor
                        .add_extra_chain_cert(extra_cert.clone())
                        .with_context(|| format!("添加证书 [{}] 的中间证书失败", c.id))?;
                }

                // 2. 从 PEM 内存字节解析私钥
                let pkey = openssl::pkey::PKey::private_key_from_pem(key_raw.as_bytes())
                    .with_context(|| format!("从内存解析私钥 [{}] 失败", c.id))?;

                acceptor
                    .set_private_key(&pkey)
                    .with_context(|| format!("设置私钥 [{}] 失败", c.id))?;
            } else {
                // 3. 传统文件路径模式
                acceptor
                    .set_certificate_chain_file(&c.cert)
                    .with_context(|| format!("加载证书链文件 [{}] 失败", c.cert))?;

                acceptor
                    .set_private_key_file(key_raw, openssl::ssl::SslFiletype::PEM)
                    .with_context(|| format!("加载证书 [{}] 的私钥文件失败", c.id))?;
            }

            acceptor
                .check_private_key()
                .with_context(|| format!("证书 [{}] 的私钥与证书链不匹配", c.id))?;

            cert_contexts.insert(c.id.clone(), acceptor.build().into_context());
            cert_configs.insert(c.id.clone(), key_pair);
            info!("已成功加载并缓存证书: {}", c.id);
        }

        let owned_default_paths = default_cert_paths.map(|(c, k)| (c.to_string(), k.to_string()));
        let mut default_context = None;
        if let Some(prev_mgr) = prev
            && prev_mgr.default_cert_paths == owned_default_paths
        {
            default_context = prev_mgr.default_context.clone();
        } else if let Some((cert_path, key_path)) = default_cert_paths
            && !cert_path.is_empty()
            && !key_path.is_empty()
        {
            let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls())
                .context("构建默认 SslAcceptor 失败")?;

            acceptor
                .set_certificate_chain_file(cert_path)
                .with_context(|| format!("加载默认证书链文件 [{}] 失败", cert_path))?;

            acceptor
                .set_private_key_file(key_path, openssl::ssl::SslFiletype::PEM)
                .with_context(|| format!("加载默认私钥文件 [{}] 失败", key_path))?;

            acceptor
                .check_private_key()
                .context("默认证书与私钥不匹配")?;

            default_context = Some(acceptor.build().into_context());
            info!("已成功加载并缓存默认证书");
        }

        Ok(Self {
            wildcard_cert_by_pattern,
            exact_cert_by_lower_domain,
            cert_contexts,
            cert_configs,
            default_cert_paths: owned_default_paths,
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
