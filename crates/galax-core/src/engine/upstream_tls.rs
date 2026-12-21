//! 服务级上游 TLS / mTLS 预编译凭据。
//!
//! # 设计原理（Why）
//! 将 PEM 文件读取、X.509 证书链与私钥解析从庞大的代际快照定义 `generation.rs` 中剥离，
//! 使上游 TLS 策略独立演进；凭据仅在配置加载/更新期解析一次，数据面热路径仅做 `Arc::clone` 零 I/O。

use std::sync::Arc;

use galax_model::UpstreamTlsConfig;
use pingora::protocols::tls::CaType;
use pingora::tls::pkey::PKey;
use pingora::tls::x509::X509;
use pingora::upstreams::peer::HttpPeer;
use pingora::utils::tls::CertKey;

/// 预编译的上游 TLS / mTLS 凭据（在配置加载期解析 PEM，热路径仅做 `Arc::clone` 零 I/O）。
#[derive(Clone)]
pub(crate) struct CompiledUpstreamTls {
    pub(crate) client_cert_key: Option<Arc<CertKey>>,
    pub(crate) ca: Option<Arc<CaType>>,
    pub(crate) verify_cert: bool,
    pub(crate) verify_hostname: bool,
}

impl CompiledUpstreamTls {
    /// 从 [`UpstreamTlsConfig`] 读取并预解析上游 mTLS 客户端证书与自定义 CA。
    ///
    /// # Errors
    /// 若证书或私钥文件读取失败、或 PEM 内容无法解析，返回附带服务名与路径上下文的错误。
    pub(crate) fn from_config(service_name: &str, cfg: &UpstreamTlsConfig) -> anyhow::Result<Self> {
        let client_cert_key = match (&cfg.client_cert, &cfg.client_key) {
            (Some(cert_path), Some(key_path)) => {
                let cert_pem = std::fs::read(cert_path).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 读取上游 mTLS 客户端证书失败 ({cert_path}): {err}"
                    )
                })?;
                let key_pem = std::fs::read(key_path).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 读取上游 mTLS 客户端私钥失败 ({key_path}): {err}"
                    )
                })?;
                let certs = X509::stack_from_pem(&cert_pem).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 解析上游 mTLS 客户端证书 PEM 失败 ({cert_path}): {err}"
                    )
                })?;
                let key = PKey::private_key_from_pem(&key_pem).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 解析上游 mTLS 客户端私钥 PEM 失败 ({key_path}): {err}"
                    )
                })?;
                Some(Arc::new(CertKey::new(certs, key)))
            }
            _ => None,
        };

        let ca = match &cfg.ca_cert {
            Some(ca_path) => {
                let ca_pem = std::fs::read(ca_path).map_err(|err| {
                    anyhow::anyhow!("服务 [{service_name}] 读取上游 CA 证书失败 ({ca_path}): {err}")
                })?;
                let certs = X509::stack_from_pem(&ca_pem).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 解析上游 CA 证书 PEM 失败 ({ca_path}): {err}"
                    )
                })?;
                Some(Arc::new(certs.into_boxed_slice()))
            }
            None => None,
        };

        Ok(Self {
            client_cert_key,
            ca,
            verify_cert: cfg.verify_cert,
            verify_hostname: cfg.verify_hostname,
        })
    }

    /// 将预编译的上游 TLS / mTLS 策略应用到 Pingora [`HttpPeer`]。
    pub(crate) fn apply_to(&self, peer: &mut HttpPeer) {
        peer.options.verify_cert = self.verify_cert;
        peer.options.verify_hostname = self.verify_hostname;
        if let Some(ref cert_key) = self.client_cert_key {
            peer.client_cert_key = Some(Arc::clone(cert_key));
        }
        if let Some(ref ca) = self.ca {
            peer.options.ca = Some(Arc::clone(ca));
        }
    }
}
