use super::models::{
    CertificateConfig, DomainConfig, DynamicConfig, MAX_OPENAPI_INLINE_CONTENT_SIZE,
    McpGlobalConfig, McpServiceConfig, OpenapiLocation, UserDefinition, UserRole,
};
use crate::discovery::DiscoveryConfig;
use crate::mcp::RESERVED_SERVICE_NAMES;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;
use crate::upstream::UpstreamTarget;
use anyhow::{Result, bail};
use std::collections::{BTreeMap, HashSet};

impl DynamicConfig {
    /// 校验配置语义(实体级规则 + 跨实体规则),全量校验唯一入口。
    ///
    /// 由各配置后端的 `ConfigStore::modify_all` 实现在闭包执行后、持久化前调用一次。
    pub fn validate(&self) -> Result<()> {
        validate_routes(&self.routes)?;
        validate_services(&self.services)?;
        let cert_ids = validate_certificates(&self.certificates)?;
        validate_domains(&self.domains, &cert_ids)?;
        validate_mcp(&self.mcp, &self.mcp_services, &self.services)?;
        validate_discovery_sources(&self.discovery_sources)?;
        validate_users(&self.users)?;
        Ok(())
    }
}

/// 实体级校验子集:路由 id、uri 非空。
pub fn validate_route_entity(route: &RouteDefinition) -> Result<()> {
    if route.id.is_empty() {
        bail!("存在空路由 id,路由 id 必须非空");
    }
    if route.uri.is_empty() {
        bail!("路由 [{}] 的 uri 为空", route.id);
    }
    // 普通路由禁止配置 mcp:// (mcp:// 为系统内置聚合路由专用)
    if matches!(UpstreamTarget::parse(&route.uri), UpstreamTarget::Mcp) {
        bail!(
            "路由 [{}] 的 uri [{}] 使用了保留的 mcp:// scheme，普通路由不支持直接代理至 MCP",
            route.id,
            route.uri
        );
    }
    // lb:// / lbs:// / lb:ws:// 等负载均衡前缀后必须跟服务名:
    // 空服务名只有到请求期 select_lb_peer 才会失败(且无明确报错),
    // 配置期拒绝让错误在保存时即暴露。
    if let UpstreamTarget::LoadBalance { service_name, .. } = UpstreamTarget::parse(&route.uri) {
        if service_name.is_empty() {
            bail!(
                "路由 [{}] 的 uri [{}] 负载均衡前缀后缺少服务名",
                route.id,
                route.uri
            );
        }
    }
    // 未识别的 scheme(如 ftp://x):parse 会把它静默当作 http 直连且 scheme
    // 残留在 host 字段中,请求期产生难排查的连接错误(且 validate 层无法拦截)。
    // 解析后 Direct 的 host 仍含 "://" 即未识别 scheme,配置期显式拒绝。
    if let UpstreamTarget::Direct { host, .. } = UpstreamTarget::parse(&route.uri) {
        // 空/纯空白 host:http:// 等已知 scheme 前缀会被 parse 剥掉且不落入
        // 下方未识别 scheme 分支,空 host 直到请求期连接才失败(且报错难懂),
        // 配置期拒绝,与上方 lb:// 空服务名的 fail-fast 一致。
        if host.trim().is_empty() {
            bail!("路由 [{}] 的 uri [{}] 直连主机为空", route.id, route.uri);
        }
        if host.contains("://") {
            bail!(
                "路由 [{}] 的 uri [{}] 使用了未识别的 scheme,仅支持 lb:// lbs:// \
                 lb:ws:// lb:wss:// lb:h2:// lb:h2c:// http:// https:// ws:// wss:// \
                 h2:// h2c:// 前缀或裸主机地址",
                route.id,
                route.uri
            );
        }
    }

    // 路由必须配置有效的 path 断言谓词，与 RouteRegistry::new 构建要求严格一致 (SEC/REL-1)
    let has_valid_path = route
        .predicates
        .path
        .as_ref()
        .map(|paths| paths.iter().any(|p| !p.trim().is_empty()))
        .unwrap_or(false);
    if !has_valid_path {
        bail!(
            "路由 [{}] 未配置 path 断言谓词，至少需要指定一条有效路径模式",
            route.id
        );
    }

    Ok(())
}

/// 跨实体:实体级校验 + 路由 id 唯一性。
fn validate_routes(routes: &[RouteDefinition]) -> Result<()> {
    let mut seen = HashSet::with_capacity(routes.len());
    for r in routes {
        validate_route_entity(r)?;
        if !seen.insert(&r.id) {
            bail!("路由 id 重复: {}", r.id);
        }
    }
    Ok(())
}

/// 实体级校验子集:证书 id/cert/key 非空。
pub fn validate_certificate_entity(certificate: &CertificateConfig) -> Result<()> {
    if certificate.id.is_empty() {
        bail!("证书 id 不能为空");
    }
    if certificate.cert.is_empty() {
        bail!("证书 [{}] 的 cert 路径不能为空", certificate.id);
    }
    if certificate.key.is_empty() {
        bail!("证书 [{}] 的 key 路径不能为空", certificate.id);
    }
    Ok(())
}

/// 跨实体:实体级校验 + 证书 id 唯一性,返回已校验的证书 id 集合供域名校验引用。
fn validate_certificates(certs: &[CertificateConfig]) -> Result<HashSet<&String>> {
    let mut seen = HashSet::with_capacity(certs.len());
    for c in certs {
        validate_certificate_entity(c)?;
        if !seen.insert(&c.id) {
            bail!("证书 id 重复: {}", c.id);
        }
    }
    Ok(seen)
}

/// 实体级校验子集:域名 host 非空。
pub fn validate_domain_entity(domain: &DomainConfig) -> Result<()> {
    if domain.host.is_empty() {
        bail!("域名 host 不能为空");
    }
    Ok(())
}

/// 跨实体:实体级校验 + host 唯一性 + 绑定证书 id 存在性。
fn validate_domains(domains: &[DomainConfig], cert_ids: &HashSet<&String>) -> Result<()> {
    let mut seen = HashSet::with_capacity(domains.len());
    for d in domains {
        validate_domain_entity(d)?;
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

/// 实体级校验子集:MCP 服务保留字约束、与 path_prefix 冲突、id 字符集(禁下划线)、
/// OpenAPI 来源必填。不依赖全量配置中的其他实体,可供行级 CRUD 复用。
///
/// 跨实体规则(id 唯一性、base_path 冲突、upstream 存在性)只在 [`DynamicConfig::validate`] 全量路径执行。
pub fn validate_mcp_entity(mcp_service: &McpServiceConfig, path_prefix: &str) -> Result<()> {
    // 保留字约束:id 不得为 sse/messages,也不得等于 path_prefix 本身
    // (避免与聚合入口 /mcp-servers/sse、/mcp-servers/messages 在路径上同构冲突)
    if RESERVED_SERVICE_NAMES.contains(&mcp_service.id.as_str()) {
        bail!(
            "MCP 服务 id [{}] 为保留字,不得使用 sse / messages",
            mcp_service.id
        );
    }
    if mcp_service.id == path_prefix {
        bail!(
            "MCP 服务 id [{}] 与全局 path_prefix [{}] 冲突",
            mcp_service.id,
            path_prefix
        );
    }
    // id 字符集:禁止下划线。聚合工具名形如 {id}_{tool},id 含下划线会使前缀分割点
    // 不唯一(服务 a 的工具 b_c 与服务 a_b 的工具 c 聚合名同为 a_b_c),引发错误分发。
    if mcp_service.id.contains('_') {
        bail!(
            "MCP 服务 id [{}] 不得含下划线(避免聚合工具名前缀歧义)",
            mcp_service.id
        );
    }
    // id 将作为 URL 路径段出现在 /mcp-servers/{id} 聚合端点与工具名前缀中,
    // 禁止 / ? # 等会破坏路径语义或查询解析的危险字符。
    if let Some(bad) = mcp_service
        .id
        .chars()
        .find(|c| matches!(c, '/' | '?' | '#' | ' ' | '\\' | '%' | '.'))
    {
        bail!(
            "MCP 服务 id [{}] 含非法字符 [{bad}],不得包含 / ? # 空格 \\ % . 等路径危险字符",
            mcp_service.id
        );
    }
    // OpenAPI 来源必填:本地路径或远程 URL 不得为空
    match &mcp_service.openapi.source {
        OpenapiLocation::Local { path } if path.trim().is_empty() => {
            bail!(
                "MCP 服务 [{}] 的 openapi.source.local.path 不能为空",
                mcp_service.id
            );
        }
        OpenapiLocation::Remote { url, .. } if url.trim().is_empty() => {
            bail!(
                "MCP 服务 [{}] 的 openapi.source.remote.url 不能为空",
                mcp_service.id
            );
        }
        OpenapiLocation::Inline { content } if content.trim().is_empty() => {
            bail!(
                "MCP 服务 [{}] 的 openapi.source.inline.content 不能为空",
                mcp_service.id
            );
        }
        OpenapiLocation::Inline { content } if content.len() > MAX_OPENAPI_INLINE_CONTENT_SIZE => {
            bail!(
                "MCP 服务 [{}] 的 openapi.source.inline.content 超过 8MB 大小限制",
                mcp_service.id
            );
        }
        _ => {}
    }
    Ok(())
}

/// 跨实体 MCP 校验:实体级规则 + id 唯一性 + upstream 存在性 + base_path 冲突。
/// 详见设计文档 §4.5。
fn validate_mcp(
    global: &McpGlobalConfig,
    mcp_services: &[McpServiceConfig],
    services: &BTreeMap<String, ServiceConfig>,
) -> Result<()> {
    let prefix = global.path_prefix.as_str();
    // path_prefix 形态校验:它是 match_endpoint 前缀匹配的基础。
    // 无前导斜杠 → 所有 /mcp-servers/... 请求 NoMatch(MCP 全量 404);
    // 空串 → strip_prefix("") 恒成功,任意单段路径都被当作 MCP 端点,
    // 遮蔽网关自身路由(全部请求进 MCP 分支)。
    if prefix.is_empty() {
        bail!("mcp.path_prefix 不能为空");
    }
    if !prefix.starts_with('/') {
        bail!("mcp.path_prefix [{}] 必须以 / 开头", prefix);
    }
    if prefix.len() > 1 && prefix.ends_with('/') {
        bail!("mcp.path_prefix [{}] 不能以 / 结尾", prefix);
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(mcp_services.len());
    // 收集非空 base_path(去尾部斜杠),用于循环后的冲突检测
    let mut base_paths: Vec<(&str, &str)> = Vec::new();
    for svc in mcp_services {
        validate_mcp_entity(svc, prefix)?;
        // id 唯一性
        if !seen.insert(svc.id.as_str()) {
            bail!("MCP 服务 id 重复: {}", svc.id);
        }
        // upstream 存在性:剥 lb:// 前缀后必须在 services 段声明,配置笔误启动即报错,
        // 而非推迟到运行时 tools/call 的 upstream_peer 失败。
        if let Some(upstream) = &svc.upstream {
            if upstream.starts_with("mcp://") {
                bail!(
                    "MCP 服务 [{}] 的 upstream [{}] 不能使用 mcp:// scheme，仅支持 lb:// 前缀或裸服务名",
                    svc.id,
                    upstream
                );
            }
            let svc_name = crate::mcp::strip_upstream_prefix(upstream);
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

    // base_path 冲突检测:不得与 path_prefix 相同,不得位于 path_prefix 之下,
    // 不得互相重复或互为前缀。
    for (i, (id_i, bp_i)) in base_paths.iter().enumerate() {
        validate_mcp_base_path_against_prefix(id_i, bp_i, prefix)?;
        for (id_j, bp_j) in base_paths.iter().skip(i + 1) {
            validate_mcp_base_path_pair(id_i, bp_i, id_j, bp_j)?;
        }
    }
    Ok(())
}

/// base_path 与全局 path_prefix 的冲突检测(全量 validate 与 MySQL 行级 CRUD 共用)。
pub fn validate_mcp_base_path_against_prefix(
    id: &str,
    base_path: &str,
    prefix: &str,
) -> Result<()> {
    if base_path == prefix {
        bail!(
            "MCP 服务 [{}] 的 base_path [{}] 与全局 path_prefix [{}] 冲突",
            id,
            base_path,
            prefix
        );
    }
    // 前缀比较用字节级「后续字符必须是 /」判定,避免 O(n²) 循环内重复 format! 分配
    if is_path_prefix_with_slash(base_path, prefix) || is_path_prefix_with_slash(prefix, base_path)
    {
        bail!(
            "MCP 服务 [{}] 的 base_path [{}] 与全局 path_prefix [{}] 互为前缀,会遮蔽默认端点",
            id,
            base_path,
            prefix
        );
    }
    Ok(())
}

/// 两个 MCP 服务 base_path 之间的冲突检测(全量 validate 与 MySQL 行级 CRUD 共用)。
pub fn validate_mcp_base_path_pair(id_i: &str, bp_i: &str, id_j: &str, bp_j: &str) -> Result<()> {
    if bp_i == bp_j {
        bail!(
            "MCP 服务 [{}] 与 [{}] 的 base_path [{}] 重复",
            id_i,
            id_j,
            bp_i
        );
    }
    if is_path_prefix_with_slash(bp_i, bp_j) || is_path_prefix_with_slash(bp_j, bp_i) {
        bail!(
            "MCP 服务 [{}] 的 base_path [{}] 与 [{}] 的 [{}] 互为前缀,端点识别歧义",
            id_i,
            bp_i,
            id_j,
            bp_j
        );
    }
    Ok(())
}

/// `a` 是否以 `b` 为路径段前缀(即 `b` 后必须紧跟 `/`)。
fn is_path_prefix_with_slash(a: &str, b: &str) -> bool {
    a.starts_with(b) && a.as_bytes().get(b.len()) == Some(&b'/')
}

/// 跨实体服务发现源校验:id 非空 + id 唯一 + Nacos server_addr 非空。
fn validate_discovery_sources(sources: &[DiscoveryConfig]) -> Result<()> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(sources.len());
    for src in sources {
        validate_discovery_source_entity(src)?;
        if !seen.insert(src.id()) {
            bail!("发现源 id 重复: {}", src.id());
        }
    }
    Ok(())
}

/// 单条发现源的实体级校验:id 非空 + Nacos server_addr 非空 + Static 服务表非空 + Dns domain/service_name 非空。
pub fn validate_discovery_source_entity(src: &DiscoveryConfig) -> Result<()> {
    let id = src.id();
    if id.is_empty() {
        bail!("发现源 id 不能为空");
    }
    if let DiscoveryConfig::Nacos { server_addr, .. } = src {
        if server_addr.trim().is_empty() {
            bail!("发现源 [{}] 的 Nacos server_addr 不能为空", id);
        }
    }
    if let DiscoveryConfig::Static { services, .. } = src {
        if services.is_empty() {
            bail!(
                "发现源 [{}] 的 Static 服务表为空(空源贡献零实例,且 ensure_id 生成的 id 会与
                其他空源碰撞为 \"static-\",请删除该源或补充服务)",
                id
            );
        }
    }
    if let DiscoveryConfig::Dns {
        domain,
        service_name,
        ip_version,
        ..
    } = src
    {
        if domain.trim().is_empty() {
            bail!("发现源 [{}] 的 Dns domain 不能为空", id);
        }
        if service_name.trim().is_empty() {
            bail!("发现源 [{}] 的 Dns service_name 不能为空", id);
        }
        if !matches!(ip_version.as_str(), "ipv4" | "ipv6" | "both") {
            bail!(
                "发现源 [{}] 的 Dns ip_version [{}] 非法, 须为 ipv4 / ipv6 / both",
                id,
                ip_version
            );
        }
    }
    if let DiscoveryConfig::Eureka { service_urls, .. } = src {
        if service_urls.is_empty() {
            bail!(
                "发现源 [{}] 的 Eureka service_urls 为空(空源贡献零实例,请删除该源或补充服务地址)",
                id
            );
        }
    }
    Ok(())
}

/// 用户名格式校验:3-32 位,仅含 a-zA-Z0-9_-。
fn is_valid_username(username: &str) -> bool {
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
pub(crate) fn validate_users(users: &[UserDefinition]) -> Result<()> {
    let mut seen: HashSet<String> = HashSet::with_capacity(users.len());
    let mut has_admin = false;
    for u in users {
        if !is_valid_username(&u.username) {
            bail!(
                "用户名 [{}] 非法:须为 3-32 位字母、数字、下划线或中划线",
                u.username
            );
        }
        if u.password_hash.is_empty() {
            bail!("用户 [{}] 的 password_hash 不能为空", u.username);
        }
        if !is_valid_phc(&u.password_hash) {
            bail!(
                "用户 [{}] 的 password_hash 不是合法的 argon2 PHC 格式(应以 $argon2 开头)",
                u.username
            );
        }
        if !seen.insert(u.username.to_ascii_lowercase()) {
            bail!("用户名重复: {}", u.username);
        }
        if u.role == UserRole::Admin {
            has_admin = true;
        }
    }
    if !users.is_empty() && !has_admin {
        bail!("用户列表非空时至少需要一个 admin 角色用户");
    }
    Ok(())
}

/// 支持的负载均衡策略名称白名单
const VALID_LB_POLICIES: &[&str] = &[
    "round_robin",
    "random",
    "weighted_round_robin",
    "wrr",
    "weighted_random",
    "wr",
    "weight",
    "least_connections",
    "least_conn",
    "lc",
    "p2c",
    "power_of_two_choices",
    "consistent_hash",
    "ch",
    "ketama",
];

/// 校验单个服务配置实体 (ROB-1)
pub fn validate_service_entity(name: &str, service: &ServiceConfig) -> Result<()> {
    if name.trim().is_empty() {
        bail!("服务名不能为空");
    }
    if name.len() > 128 {
        bail!("服务名 [{}] 长度超出 128 字符限制", name);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        bail!(
            "服务名 [{}] 包含非法字符，仅支持字母、数字、下划线、中划线和点",
            name
        );
    }

    // 校验 lb_policy
    let policy_clean = service.lb_policy.trim().to_ascii_lowercase();
    if !policy_clean.is_empty() && !VALID_LB_POLICIES.contains(&policy_clean.as_str()) {
        bail!(
            "服务 [{}] 配置了未知的负载均衡策略 [{}]，可用策略: {:?}",
            name,
            service.lb_policy,
            VALID_LB_POLICIES
        );
    }

    // 校验 health_check
    if let Some(ref hc) = service.health_check {
        let check_type = hc.check_type.trim().to_ascii_lowercase();
        if !matches!(check_type.as_str(), "tcp" | "http" | "https") {
            bail!(
                "服务 [{}] 的健康检查类型 [{}] 非法，仅支持 tcp / http / https",
                name,
                hc.check_type
            );
        }
        if hc.interval_secs == 0 {
            bail!("服务 [{}] 的健康检查 interval_secs 必须大于 0", name);
        }
        if hc.timeout_ms == 0 {
            bail!("服务 [{}] 的健康检查 timeout_ms 必须大于 0", name);
        }
        if hc.consecutive_success == 0 {
            bail!("服务 [{}] 的健康检查 consecutive_success 必须大于 0", name);
        }
        if hc.consecutive_failure == 0 {
            bail!("服务 [{}] 的健康检查 consecutive_failure 必须大于 0", name);
        }
        if matches!(check_type.as_str(), "http" | "https") {
            if hc.path.trim().is_empty() {
                bail!("服务 [{}] 的 HTTP/HTTPS 健康检查 path 不能为空", name);
            }
            if !hc.path.starts_with('/') {
                bail!(
                    "服务 [{}] 的 HTTP/HTTPS 健康检查 path [{}] 必须以 / 开头",
                    name,
                    hc.path
                );
            }
        }
    }

    // 校验 timeout
    if let Some(ref to) = service.timeout {
        if let Some(ref tk) = to.tcp_keepalive {
            if let Some(count) = tk.count {
                if count == 0 {
                    bail!("服务 [{}] 的 tcp_keepalive.count 必须大于 0", name);
                }
            }
        }
    }

    Ok(())
}

/// 跨实体校验服务配置集合 (ROB-1)
pub fn validate_services(services: &BTreeMap<String, ServiceConfig>) -> Result<()> {
    for (name, svc) in services {
        validate_service_entity(name, svc)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::HealthCheckConfig;

    #[test]
    fn test_validate_services_valid() {
        let mut services = BTreeMap::new();
        let svc = ServiceConfig {
            lb_policy: "round_robin".to_string(),
            health_check: Some(HealthCheckConfig {
                check_type: "http".to_string(),
                path: "/health".to_string(),
                interval_secs: 5,
                timeout_ms: 1000,
                consecutive_success: 2,
                consecutive_failure: 3,
                parallel: false,
            }),
            ..Default::default()
        };
        services.insert("user-service".to_string(), svc);

        assert!(validate_services(&services).is_ok());
    }

    #[test]
    fn test_validate_services_invalid_policy() {
        let mut services = BTreeMap::new();
        let svc = ServiceConfig {
            lb_policy: "invalid_policy_name".to_string(),
            ..Default::default()
        };
        services.insert("user-service".to_string(), svc);

        assert!(validate_services(&services).is_err());
    }

    #[test]
    fn test_validate_services_invalid_health_check() {
        let mut services = BTreeMap::new();
        let svc = ServiceConfig {
            health_check: Some(HealthCheckConfig {
                check_type: "http".to_string(),
                path: "health_without_slash".to_string(),
                interval_secs: 0, // 非法 0
                timeout_ms: 1000,
                consecutive_success: 2,
                consecutive_failure: 3,
                parallel: false,
            }),
            ..Default::default()
        };
        services.insert("user-service".to_string(), svc);

        assert!(validate_services(&services).is_err());
    }
}
