use anyhow::{Context, Result, bail};
pub use galax_common::{
    CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, HttpsMode, McpGlobalConfig,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, RouteDefinition, ServiceConfig,
    UpstreamProtocol,
};
use std::collections::{BTreeMap, HashSet};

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
        validate_mcp(&self.mcp, &self.mcp_services, &self.services)?;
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

/// 校验 MCP 配置:保留字约束、id 唯一性与字符集、OpenAPI 来源必填、upstream 存在性。
/// 详见设计文档 §4.5。
fn validate_mcp(
    global: &McpGlobalConfig,
    mcp_services: &[McpServiceConfig],
    services: &BTreeMap<String, ServiceConfig>,
) -> Result<()> {
    let prefix = global.path_prefix.as_str();
    let mut seen: HashSet<&str> = HashSet::with_capacity(mcp_services.len());
    // 收集非空 base_path(去尾部斜杠),用于循环后的冲突检测
    let mut base_paths: Vec<(&str, &str)> = Vec::new();
    for svc in mcp_services {
        // 保留字约束:id 不得为 sse/messages,也不得等于 path_prefix 本身
        // (避免与聚合入口 /mcp-servers/sse、/mcp-servers/messages 在路径上同构冲突)
        if galax_mcp::protocol::RESERVED_SERVICE_NAMES.contains(&svc.id.as_str()) {
            bail!("MCP 服务 id [{}] 为保留字,不得使用 sse / messages", svc.id);
        }
        if svc.id == prefix {
            bail!(
                "MCP 服务 id [{}] 与全局 path_prefix [{}] 冲突",
                svc.id,
                prefix
            );
        }
        // id 字符集:禁止下划线。聚合工具名形如 {id}_{tool},id 含下划线会使前缀分割点
        // 不唯一(服务 a 的工具 b_c 与服务 a_b 的工具 c 聚合名同为 a_b_c),引发错误分发。
        if svc.id.contains('_') {
            bail!(
                "MCP 服务 id [{}] 不得含下划线(避免聚合工具名前缀歧义)",
                svc.id
            );
        }
        // id 唯一性
        if !seen.insert(svc.id.as_str()) {
            bail!("MCP 服务 id 重复: {}", svc.id);
        }
        // OpenAPI 来源必填:本地路径或远程 URL 不得为空
        match &svc.openapi.source {
            OpenapiLocation::Local { path } if path.trim().is_empty() => {
                bail!(
                    "MCP 服务 [{}] 的 openapi.source.local.path 不能为空",
                    svc.id
                );
            }
            OpenapiLocation::Remote { url, .. } if url.trim().is_empty() => {
                bail!(
                    "MCP 服务 [{}] 的 openapi.source.remote.url 不能为空",
                    svc.id
                );
            }
            _ => {}
        }
        // upstream 存在性:剥 lb:// 前缀后必须在 services 段声明,配置笔误启动即报错,
        // 而非推迟到运行时 tools/call 的 upstream_peer 失败(问题 10)。
        if let Some(upstream) = &svc.upstream {
            let svc_name = galax_mcp::strip_upstream_prefix(upstream);
            if !services.contains_key(svc_name) {
                bail!(
                    "MCP 服务 [{}] 的 upstream [{}] 未在 services 段声明(剥前缀后为 [{}])",
                    svc.id,
                    upstream,
                    svc_name
                );
            }
        }
        // 收集 base_path 供循环后冲突检测
        if let Some(bp) = &svc.base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if !bp_trimmed.is_empty() {
                base_paths.push((svc.id.as_str(), bp_trimmed));
            }
        }
    }

    // base_path 冲突检测:不得与 path_prefix 相同,不得互相重复或互为前缀,
    // 否则 match_endpoint_custom 的遍历匹配会产生歧义(端点识别问题 13)
    for (i, (id_i, bp_i)) in base_paths.iter().enumerate() {
        if *bp_i == prefix {
            bail!(
                "MCP 服务 [{}] 的 base_path [{}] 与全局 path_prefix [{}] 冲突",
                id_i,
                bp_i,
                prefix
            );
        }
        for (id_j, bp_j) in base_paths.iter().skip(i + 1) {
            if bp_i == bp_j {
                bail!(
                    "MCP 服务 [{}] 与 [{}] 的 base_path [{}] 重复",
                    id_i,
                    id_j,
                    bp_i
                );
            }
            if bp_i.starts_with(&format!("{}/", bp_j)) || bp_j.starts_with(&format!("{}/", bp_i)) {
                bail!(
                    "MCP 服务 [{}] 的 base_path [{}] 与 [{}] 的 [{}] 互为前缀,端点识别歧义",
                    id_i,
                    bp_i,
                    id_j,
                    bp_j
                );
            }
        }
    }
    Ok(())
}
