mod discovery;
mod mcp;
mod route;
mod service;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use super::error::ConfigValidationError;
use super::models::{
    AdminConfig, CertificateConfig, DomainConfig, DynamicConfig, RuntimeConfig, UserDefinition,
    UserRole,
};
use crate::plugin::PluginDefinition;

pub use discovery::{validate_discovery_source_entity, validate_discovery_sources};
pub use mcp::{
    validate_mcp_base_path_against_prefix, validate_mcp_base_path_pair, validate_mcp_entity,
};
pub use route::validate_route_entity;
pub use service::{validate_service_entity, validate_services};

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
    /// 仅检查路由、插件、服务、TLS、MCP 与发现源，不读取任何管理面字段。
    ///
    /// # Errors
    /// 当任意数据面实体或跨实体规则校验失败时返回配置校验错误。
    pub fn validate(&self) -> ConfigValidationResult<()> {
        route::validate_routes(&self.routes)?;
        validate_plugins("全局", &self.global_plugins)?;
        service::validate_services(&self.services)?;
        let cert_ids = validate_certificates(&self.certificates)?;
        validate_domains(&self.domains, &cert_ids)?;
        mcp::validate_mcp(&self.mcp, &self.mcp_services, &self.services)?;
        discovery::validate_discovery_sources(&self.discovery_sources)?;
        Ok(())
    }
}

impl AdminConfig {
    /// 校验管理面配置语义。
    ///
    /// # Errors
    /// 当用户字段非法、用户名重复或缺少管理员时返回配置校验错误。
    pub fn validate(&self) -> ConfigValidationResult<()> {
        validate_users(&self.users)
    }
}

impl DynamicConfig {
    /// 校验配置语义(实体级规则 + 跨实体规则),全量校验唯一入口。
    ///
    /// 由各配置后端的 `ConfigStore::modify_all` 实现在闭包执行后、持久化前调用一次。
    ///
    /// # Errors
    /// 当任意实体级或跨实体规则校验失败时返回包装了 [`ConfigValidationError`] 的错误。
    pub fn validate(&self) -> ConfigValidationResult<()> {
        self.runtime().validate()?;
        self.admin().validate()?;
        Ok(())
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
    if certificate.key.trim().is_empty() {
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

/// 实体级校验子集:域名 host 去除空白后非空，且若显式填写了 certificate_id 则不得为空白串。
pub fn validate_domain_entity(domain: &DomainConfig) -> ConfigValidationResult<()> {
    if domain.host.trim().is_empty() {
        return Err(validation_err("域名 host 不能为空"));
    }
    if let Some(ref cert_id) = domain.certificate_id
        && cert_id.trim().is_empty()
    {
        return Err(validation_err(format!(
            "域名 [{}] 绑定的 certificate_id 不能为空白字符串",
            domain.host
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

/// 用户名格式校验:3-32 位,仅含 `a-zA-Z0-9_-`。
pub fn is_valid_username(username: &str) -> bool {
    let len = username.len();
    if !(3..=32).contains(&len) {
        return false;
    }
    username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// argon2 PHC 格式轻量校验:以 `$argon2` 开头且至少含算法段与一段后续内容。
pub(crate) fn is_valid_phc(phc: &str) -> bool {
    phc.starts_with("$argon2") && phc.matches('$').count() >= 2
}

/// 跨实体用户校验:username 格式 + 唯一性 + 至少一个 admin + password_hash 非空。
pub(crate) fn validate_users(users: &[UserDefinition]) -> ConfigValidationResult<()> {
    let mut seen: HashSet<String> = HashSet::with_capacity(users.len());
    let mut has_admin = false;
    for u in users {
        if !is_valid_username(&u.username) {
            return Err(validation_err(format!(
                "用户名 [{}] 非法:须为 3-32 位字母、数字、下划线或中划线",
                u.username
            )));
        }
        if u.password_hash.is_empty() {
            return Err(validation_err(format!(
                "用户 [{}] 的 password_hash 不能为空",
                u.username
            )));
        }
        if !is_valid_phc(&u.password_hash) {
            return Err(validation_err(format!(
                "用户 [{}] 的 password_hash 不是合法的 argon2 PHC 格式(应以 $argon2 开头)",
                u.username
            )));
        }
        if !seen.insert(u.username.to_ascii_lowercase()) {
            return Err(validation_err(format!("用户名重复: {}", u.username)));
        }
        if u.role == UserRole::Admin {
            has_admin = true;
        }
    }
    if !users.is_empty() && !has_admin {
        return Err(validation_err("用户列表非空时至少需要一个 admin 角色用户"));
    }
    Ok(())
}
