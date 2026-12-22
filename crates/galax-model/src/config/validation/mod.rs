mod discovery;
mod mcp;
mod route;
mod service;
mod static_site;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use super::error::ConfigValidationError;
use super::models::{
    CertificateConfig, ClientAuthMode, DomainClientAuthConfig, DomainConfig, DynamicConfig,
    HttpsMode, RuntimeConfig,
};
use crate::plugin::PluginDefinition;

pub use discovery::{validate_discovery_source_entity, validate_discovery_sources};
pub use mcp::{
    validate_mcp_base_path_against_prefix, validate_mcp_base_path_pair, validate_mcp_entity,
};
pub use route::validate_route_entity;
pub use service::{validate_service_entity, validate_services};
pub use static_site::{
    CompiledStaticRules, RESERVED_STATIC_RESPONSE_HEADERS, compile_static_site_rules,
    validate_static_site_entity, validate_static_sites,
};

/// 领域配置校验统一结果类型。
pub type ConfigValidationResult<T> = Result<T, ConfigValidationError>;

/// 构造统一的 [`ConfigValidationError`]。
#[inline]
pub(super) fn validation_err(msg: impl Into<String>) -> ConfigValidationError {
    ConfigValidationError::new(msg)
}

impl RuntimeConfig {
    /// 校验数据面运行时配置语义。
    ///
    /// 仅检查静态站点、路由、插件、服务、TLS、MCP 与发现源，不读取任何管理面字段。
    ///
    /// # Errors
    /// 当任意数据面实体或跨实体规则校验失败时返回配置校验错误。
    pub fn validate(&self) -> ConfigValidationResult<()> {
        let static_site_ids = validate_static_sites(&self.static_sites)?;
        route::validate_routes(&self.routes, &static_site_ids)?;
        validate_plugins("全局", &self.global_plugins)?;
        service::validate_services(&self.services)?;
        let cert_ids = validate_certificates(&self.certificates)?;
        validate_domains(&self.domains, &cert_ids)?;
        mcp::validate_mcp(&self.mcp, &self.mcp_services, &self.services)?;
        discovery::validate_discovery_sources(&self.discovery_sources)?;
        Ok(())
    }
}

impl DynamicConfig {
    /// 校验配置语义(实体级规则 + 跨实体规则),全量校验唯一入口。
    ///
    /// 由各配置后端的 `ConfigBackend::modify_all` 实现在闭包执行后、持久化前调用一次。
    ///
    /// # Errors
    /// 当任意实体级或跨实体规则校验失败时返回包装了 [`ConfigValidationError`] 的错误。
    pub fn validate(&self) -> ConfigValidationResult<()> {
        self.runtime().validate()
    }
}

/// 校验插件定义列表：每条插件的 `name` 去除空白后必须非空。
pub(super) fn validate_plugins(
    scope: &str,
    plugins: &[PluginDefinition],
) -> ConfigValidationResult<()> {
    for (idx, p) in plugins.iter().enumerate() {
        if p.name.trim().is_empty() {
            return Err(validation_err(format!(
                "{scope}插件列表第 {} 项存在空插件名",
                idx + 1
            )));
        }
    }
    Ok(())
}

/// 校验域名/Host 断言模式格式：禁止空白与端口/路径字符，通配符仅允许前导 `*.` 单个 label。
pub fn validate_host_pattern(pattern: &str) -> ConfigValidationResult<()> {
    if pattern.trim() != pattern
        || pattern
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(validation_err(format!(
            "域名/Host 模式 [{pattern}] 不能包含空白或控制字符"
        )));
    }
    if pattern.is_empty()
        || pattern
            .chars()
            .any(|ch| matches!(ch, '/' | '\\' | '?' | '#' | '@' | ':' | '[' | ']'))
    {
        return Err(validation_err(format!(
            "域名/Host 模式 [{pattern}] 含非法字符（不得包含端口、路径或 scheme 字符）"
        )));
    }
    let suffix = if pattern == "*" {
        return Err(validation_err("域名/Host 模式不得使用全局通配符 *"));
    } else if let Some(suffix) = pattern.strip_prefix("*.") {
        suffix
    } else if pattern.contains('*') {
        return Err(validation_err(format!(
            "域名/Host 模式 [{pattern}] 的通配符仅允许出现在最左侧单个 label（*.example.com）"
        )));
    } else {
        pattern
    };
    if suffix.is_empty() || suffix.contains('*') || suffix.len() > 253 {
        return Err(validation_err(format!(
            "域名/Host 模式 [{pattern}] 格式非法"
        )));
    }
    for label in suffix.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(validation_err(format!(
                "域名/Host 模式 [{pattern}] 包含非法域名标签 [{label}]"
            )));
        }
    }
    Ok(())
}

/// 实体级校验子集:证书 id/cert/key 去除空白后均非空。
pub fn validate_certificate_entity(certificate: &CertificateConfig) -> ConfigValidationResult<()> {
    if certificate.id.trim().is_empty() {
        return Err(validation_err("证书 id 不能为空"));
    }
    if certificate.cert.trim().is_empty() {
        return Err(validation_err(format!(
            "证书 [{}] 的 cert 路径或内容不能为空",
            certificate.id
        )));
    }
    if certificate.key.expose_secret().trim().is_empty() {
        return Err(validation_err(format!(
            "证书 [{}] 的 key 路径或内容不能为空",
            certificate.id
        )));
    }
    Ok(())
}

/// 跨实体:实体级校验 + 证书 id 唯一性,返回已校验的证书 id 集合供域名校验引用。
fn validate_certificates(certs: &[CertificateConfig]) -> ConfigValidationResult<HashSet<&String>> {
    let mut seen = HashSet::with_capacity(certs.len());
    for c in certs {
        validate_certificate_entity(c)?;
        if !seen.insert(&c.id) {
            return Err(validation_err(format!("证书 id 重复: {}", c.id)));
        }
    }
    Ok(seen)
}

/// 实体级校验子集:域名 host 去除空白后非空；启用强制 HTTPS 重定向时必须绑定非空 certificate_id。
pub fn validate_domain_entity(domain: &DomainConfig) -> ConfigValidationResult<()> {
    if domain.host.trim().is_empty() {
        return Err(validation_err("域名 host 不能为空"));
    }
    validate_host_pattern(&domain.host)?;
    if let Some(ref cert_id) = domain.certificate_id
        && cert_id.trim().is_empty()
    {
        return Err(validation_err(format!(
            "域名 [{}] 绑定的 certificate_id 不能为空白字符串",
            domain.host
        )));
    }
    if domain.https_mode == HttpsMode::Force && domain.certificate_id.is_none() {
        return Err(validation_err(format!(
            "域名 [{}] 启用 https_mode=force 时必须绑定 certificate_id",
            domain.host
        )));
    }
    if let Some(ref client_auth) = domain.client_auth {
        validate_domain_client_auth(&domain.host, domain.certificate_id.is_some(), client_auth)?;
    }
    Ok(())
}

fn validate_domain_client_auth(
    host: &str,
    has_cert: bool,
    client_auth: &DomainClientAuthConfig,
) -> ConfigValidationResult<()> {
    if client_auth.mode == ClientAuthMode::None {
        return Ok(());
    }
    if !has_cert {
        return Err(validation_err(format!(
            "域名 [{host}] 启用 mTLS 客户端认证时必须绑定 certificate_id"
        )));
    }
    let ca_non_empty = client_auth
        .ca_cert
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if !ca_non_empty {
        return Err(validation_err(format!(
            "域名 [{host}] 启用 mTLS 客户端认证时必须配置 client_auth.ca_cert"
        )));
    }
    if let Some(depth) = client_auth.verify_depth
        && !(1..=16).contains(&depth)
    {
        return Err(validation_err(format!(
            "域名 [{host}] 的 client_auth.verify_depth ({depth}) 必须在 1..=16 范围内"
        )));
    }
    Ok(())
}

/// 跨实体:实体级校验 + host 唯一性 + 绑定证书 id 存在性。
fn validate_domains(
    domains: &[DomainConfig],
    cert_ids: &HashSet<&String>,
) -> ConfigValidationResult<()> {
    let mut seen = HashSet::with_capacity(domains.len());
    for d in domains {
        validate_domain_entity(d)?;
        let normalized = d.host.trim().to_ascii_lowercase();
        if !seen.insert(normalized) {
            return Err(validation_err(format!(
                "域名 host 重复(大小写不敏感): {}",
                d.host
            )));
        }
        if let Some(cert_id) = &d.certificate_id
            && !cert_ids.contains(cert_id)
        {
            return Err(validation_err(format!(
                "域名 [{}] 绑定的证书 id [{}] 不存在",
                d.host, cert_id
            )));
        }
    }
    Ok(())
}
