use anyhow::{Context, Result, bail};
pub use galax_common::{
    CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, HttpsMode, RouteDefinition,
    ServiceConfig, UpstreamProtocol,
};
use std::collections::HashSet;

pub trait DynamicConfigExt {
    fn parse_yaml(content: &str) -> Result<Self>
    where
        Self: Sized;
    fn validate(&self) -> Result<()>;
}

impl DynamicConfigExt for DynamicConfig {
    /// 从 YAML 字符串反序列化并做语义校验。
    fn parse_yaml(content: &str) -> Result<Self> {
        let config: DynamicConfig =
            serde_yaml::from_str(content).context("解析动态配置内容失败")?;
        config.validate().context("动态配置语义校验失败")?;
        Ok(config)
    }

    /// 校验配置语义
    fn validate(&self) -> Result<()> {
        validate_routes(&self.routes)?;
        let cert_ids = validate_certificates(&self.certificates)?;
        validate_domains(&self.domains, &cert_ids)?;
        Ok(())
    }
}

/// 校验路由列表:id 非空、uri 非空、id 不重复。
fn validate_routes(routes: &[RouteDefinition]) -> Result<()> {
    let mut seen = HashSet::with_capacity(routes.len());
    for r in routes {
        if r.id.is_empty() {
            bail!("存在空路由 id,路由 id 必须非空");
        }
        if r.uri.is_empty() {
            bail!("路由 [{}] 的 uri 为空", r.id);
        }
        if !seen.insert(&r.id) {
            bail!("路由 id 重复: {}", r.id);
        }
    }
    Ok(())
}

/// 校验证书列表:id/cert/key 非空、id 不重复,返回已校验的证书 id 集合供域名校验引用。
fn validate_certificates(certs: &[CertificateConfig]) -> Result<HashSet<&String>> {
    let mut seen = HashSet::with_capacity(certs.len());
    for c in certs {
        if c.id.is_empty() {
            bail!("证书 id 不能为空");
        }
        if c.cert.is_empty() {
            bail!("证书 [{}] 的 cert 路径不能为空", c.id);
        }
        if c.key.is_empty() {
            bail!("证书 [{}] 的 key 路径不能为空", c.id);
        }
        if !seen.insert(&c.id) {
            bail!("证书 id 重复: {}", c.id);
        }
    }
    Ok(seen)
}

/// 校验域名列表:host 非空、不重复,绑定的证书 id 必须存在于已校验的证书集合中。
fn validate_domains(domains: &[DomainConfig], cert_ids: &HashSet<&String>) -> Result<()> {
    let mut seen = HashSet::with_capacity(domains.len());
    for d in domains {
        if d.host.is_empty() {
            bail!("域名 host 不能为空");
        }
        if !seen.insert(&d.host) {
            bail!("域名 host 重复: {}", d.host);
        }
        if let Some(cert_id) = &d.certificate_id {
            if !cert_ids.contains(cert_id) {
                bail!("域名 [{}] 绑定的证书 id [{}] 不存在", d.host, cert_id);
            }
        }
    }
    Ok(())
}
