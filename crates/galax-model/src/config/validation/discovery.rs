use std::collections::HashSet;

use super::ConfigValidationResult;
use super::validation_err;
use crate::discovery::DiscoveryConfig;

/// 跨实体服务发现源校验:实体级规则 + id 唯一性。
pub fn validate_discovery_sources(sources: &[DiscoveryConfig]) -> ConfigValidationResult<()> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(sources.len());
    for src in sources {
        validate_discovery_source_entity(src)?;
        if !seen.insert(src.id()) {
            return Err(validation_err(format!("发现源 id 重复: {}", src.id())));
        }
    }
    Ok(())
}

/// 单条发现源的实体级校验:id 非空 + 各源必填字段校验。
///
/// `Dns.ip_version` 已在反序列化阶段通过 [`crate::IpVersion`] 强类型约束。
///
/// # Errors
/// 当发现源 id 或关键配置字段为空时返回 [`crate::config::ConfigValidationError`]。
pub fn validate_discovery_source_entity(src: &DiscoveryConfig) -> ConfigValidationResult<()> {
    let id = src.id();
    if id.trim().is_empty() {
        return Err(validation_err("发现源 id 不能为空"));
    }
    match src {
        DiscoveryConfig::Nacos { server_addr, .. } if server_addr.trim().is_empty() => {
            return Err(validation_err(format!(
                "发现源 [{}] 的 Nacos server_addr 不能为空",
                id
            )));
        }
        DiscoveryConfig::Static { services, .. } if services.is_empty() => {
            return Err(validation_err(format!(
                "发现源 [{}] 的 Static 服务表为空(空源贡献零实例,且 ensure_id 生成的 id 会与\
                 其他空源碰撞为 \"static-\",请删除该源或补充服务)",
                id
            )));
        }
        DiscoveryConfig::Dns {
            domain,
            service_name,
            ..
        } => {
            if domain.trim().is_empty() {
                return Err(validation_err(format!(
                    "发现源 [{}] 的 Dns domain 不能为空",
                    id
                )));
            }
            if service_name.trim().is_empty() {
                return Err(validation_err(format!(
                    "发现源 [{}] 的 Dns service_name 不能为空",
                    id
                )));
            }
        }
        DiscoveryConfig::Eureka { service_urls, .. } if service_urls.is_empty() => {
            return Err(validation_err(format!(
                "发现源 [{}] 的 Eureka service_urls 为空(空源贡献零实例,请删除该源或补充服务地址)",
                id
            )));
        }
        DiscoveryConfig::Kubernetes {
            api_server,
            namespace,
            ca_cert_path,
            ..
        } => {
            if let Some(server) = api_server
                && server.trim().is_empty()
            {
                return Err(validation_err(format!(
                    "发现源 [{}] 的 Kubernetes api_server 不能为空字符串",
                    id
                )));
            }
            if let Some(ns) = namespace
                && ns.trim().is_empty()
            {
                return Err(validation_err(format!(
                    "发现源 [{}] 的 Kubernetes namespace 不能为空字符串",
                    id
                )));
            }
            if let Some(ca) = ca_cert_path
                && ca.trim().is_empty()
            {
                return Err(validation_err(format!(
                    "发现源 [{}] 的 Kubernetes ca_cert_path 不能为空字符串",
                    id
                )));
            }
        }
        _ => {}
    }
    Ok(())
}
