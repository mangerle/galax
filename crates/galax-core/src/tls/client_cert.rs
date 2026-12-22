//! 下游 mTLS 客户端证书身份摘要提取与透传请求头常量定义。

use std::fmt::Write;
use std::net::Ipv6Addr;

use openssl::hash::MessageDigest;
use openssl::x509::{X509NameRef, X509Ref, X509VerifyResult};
use pingora::tls::ssl::SslRef;

use galax_plugin::ClientCertInfo;

/// 透传至上游的客户端证书身份请求头清单（统一用于防伪造剥离与注入）。
pub(crate) const MTLS_HEADERS: [&str; 6] = [
    "x-ssl-client-verify",
    "x-ssl-client-dn",
    "x-ssl-client-issuer",
    "x-ssl-client-serial",
    "x-ssl-client-fingerprint",
    "x-ssl-client-san",
];

/// 将 OpenSSL `X509NameRef` 格式化为可读 DN 字符串（`CN=...,O=...`）。
fn format_x509_name(name: &X509NameRef) -> String {
    let mut parts = Vec::new();
    for entry in name.entries() {
        let key = entry.object().nid().short_name().unwrap_or("?");
        if let Ok(val) = std::str::from_utf8(entry.data().as_slice())
            && !val.contains('\0')
        {
            parts.push(format!("{key}={val}"));
        }
    }
    parts.join(",")
}

fn format_serial_hex(cert: &X509Ref) -> String {
    cert.serial_number()
        .to_bn()
        .ok()
        .and_then(|bn| bn.to_hex_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn format_sha256_hex(cert: &X509Ref) -> String {
    cert.digest(MessageDigest::sha256())
        .map(|d| {
            let mut hex = String::with_capacity(d.as_ref().len() * 2);
            for b in d.as_ref() {
                let _ = write!(&mut hex, "{b:02x}");
            }
            hex
        })
        .unwrap_or_default()
}

fn format_san_list(cert: &X509Ref) -> String {
    let Some(names) = cert.subject_alt_names() else {
        return String::new();
    };
    let mut items = Vec::with_capacity(names.len());
    for name in names {
        if let Some(dns) = name.dnsname() {
            items.push(format!("DNS:{dns}"));
        } else if let Some(uri) = name.uri() {
            items.push(format!("URI:{uri}"));
        } else if let Some(email) = name.email() {
            items.push(format!("email:{email}"));
        } else if let Some(ip) = name.ipaddress() {
            if ip.len() == 4 {
                items.push(format!("IP:{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]));
            } else if ip.len() == 16
                && let Ok(octets) = <[u8; 16]>::try_from(ip)
            {
                items.push(format!("IP:{}", Ipv6Addr::from(octets)));
            }
        }
    }
    items.join(",")
}

/// 快速判断 TLS 连接是否存在客户端证书或校验异常（用于在普通单向 HTTPS 热路径上跳过完整 X.509 解析）。
#[inline]
pub(crate) fn has_client_cert_or_error(ssl: &SslRef) -> bool {
    ssl.verify_result() != X509VerifyResult::OK || ssl.peer_certificate().is_some()
}

/// 从 Pingora 下游 OpenSSL `SslRef` 提取经过验证的客户端证书身份摘要。
pub(crate) fn extract_client_cert_info(ssl: &SslRef) -> Option<ClientCertInfo> {
    let verify_result = ssl.verify_result();
    let peer_cert = ssl.peer_certificate();
    if peer_cert.is_none() && verify_result == X509VerifyResult::OK {
        return None;
    }

    let verify = if verify_result == X509VerifyResult::OK {
        if peer_cert.is_some() {
            "SUCCESS".to_string()
        } else {
            "NONE".to_string()
        }
    } else {
        format!("FAILED:{}", verify_result.error_string())
    };

    let Some(cert) = peer_cert else {
        return Some(ClientCertInfo {
            verify,
            ..Default::default()
        });
    };

    Some(ClientCertInfo {
        verify,
        subject_dn: format_x509_name(cert.subject_name()),
        issuer_dn: format_x509_name(cert.issuer_name()),
        san: format_san_list(&cert),
        serial: format_serial_hex(&cert),
        fingerprint_sha256: format_sha256_hex(&cert),
    })
}
