use anyhow::{Context, Result, bail};
pub use galax_common::{
    CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, ServiceConfig,
    UpstreamProtocol,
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
        let mut seen_routes = HashSet::with_capacity(self.routes.len());
        for r in &self.routes {
            if r.id.is_empty() {
                bail!("存在空路由 id,路由 id 必须非空");
            }
            if r.uri.is_empty() {
                bail!("路由 [{}] 的 uri 为空", r.id);
            }
            if !seen_routes.insert(&r.id) {
                bail!("路由 id 重复: {}", r.id);
            }
        }

        let mut seen_certs = HashSet::with_capacity(self.certificates.len());
        for c in &self.certificates {
            if c.id.is_empty() {
                bail!("证书 id 不能为空");
            }
            if c.cert.is_empty() {
                bail!("证书 [{}] 的 cert 路径不能为空", c.id);
            }
            if c.key.is_empty() {
                bail!("证书 [{}] 的 key 路径不能为空", c.id);
            }
            if !seen_certs.insert(&c.id) {
                bail!("证书 id 重复: {}", c.id);
            }
        }

        let mut seen_domains = HashSet::with_capacity(self.domains.len());
        for d in &self.domains {
            if d.host.is_empty() {
                bail!("域名 host 不能为空");
            }
            if d.enable_https != "off" && d.enable_https != "on" && d.enable_https != "force" {
                bail!(
                    "域名 [{}] 的 enable_https 值 [{}] 不合法，必须为 off、on 或 force 之一",
                    d.host,
                    d.enable_https
                );
            }
            if !seen_domains.insert(&d.host) {
                bail!("域名 host 重复: {}", d.host);
            }
            if let Some(cert_id) = &d.certificate_id {
                if !seen_certs.contains(cert_id) {
                    bail!("域名 [{}] 绑定的证书 id [{}] 不存在", d.host, cert_id);
                }
            }
        }

        Ok(())
    }
}
