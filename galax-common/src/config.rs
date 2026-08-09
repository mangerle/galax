use crate::discovery::DiscoveryConfig;
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// HTTPS 模式枚举，控制域名的 HTTP/HTTPS 策略。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HttpsMode {
    /// 仅 HTTP，不启用 HTTPS（默认）
    #[default]
    Off,
    /// 同时支持 HTTP 和 HTTPS
    On,
    /// 强制将 HTTP 请求重定向至 HTTPS
    Force,
}

/// 动态证书配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertificateConfig {
    /// 证书唯一标识
    pub id: String,
    /// 证书 PEM 文件路径或内容
    pub cert: String,
    /// 私钥 PEM 文件路径或内容
    pub key: String,
}

/// 动态域名配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainConfig {
    /// 域名，例如 "api.example.com" 或 "*.example.com"
    pub host: String,
    /// 绑定的证书唯一标识，为空表示不绑定证书（仅明文 HTTP）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_id: Option<String>,
    /// HTTPS 模式：关闭 / 开启 / 强制重定向
    #[serde(default)]
    pub https_mode: HttpsMode,
}

/// 用户角色
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    /// 管理员:可管理用户 + 全部业务配置
    Admin,
    /// 普通用户:仅业务配置,不能 CRUD 用户
    User,
}

/// 控制台用户定义
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserDefinition {
    /// 用户名(唯一键,匹配 ^[a-zA-Z0-9_-]{3,32}$)
    pub username: String,
    /// 角色
    pub role: UserRole,
    /// argon2id PHC 编码字符串(含 per-user salt + 代价参数)。
    /// 示例:$argon2id$v=19$m=19456,t=2,p=1$<base64-salt>$<base64-hash>
    pub password_hash: String,
    /// 创建时间(Unix 秒)
    pub created_at: i64,
    /// 最后修改密码时间(Unix 秒)
    pub updated_at: i64,
}

/// 手写 Debug:password_hash 输出 `******`,避免哈希值进日志(最小披露原则)。
impl std::fmt::Debug for UserDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserDefinition")
            .field("username", &self.username)
            .field("role", &self.role)
            .field("password_hash", &"******")
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 动态配置内容视图。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicConfig {
    /// 路由定义列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteDefinition>,
    /// 全局插件列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_plugins: Vec<PluginDefinition>,
    /// 服务级配置映射
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, ServiceConfig>,
    /// 证书列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub certificates: Vec<CertificateConfig>,
    /// 域名列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<DomainConfig>,
    /// MCP 全局配置(端点前缀、SSE 端点形态等),详见设计文档 §4.1。
    #[serde(default, skip_serializing_if = "is_default_mcp_config")]
    pub mcp: McpGlobalConfig,
    /// MCP 服务列表,随动态配置热更新,详见设计文档 §4.2。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_services: Vec<McpServiceConfig>,
    /// 服务发现源列表(静态/Nacos),随动态配置热更新,详见 docs/discovery_design.md。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovery_sources: Vec<DiscoveryConfig>,
    /// 控制台用户列表(随动态配置热更新)。
    /// 为空表示未初始化,控制台进入首次引导流程(见 docs/console_auth_design.md)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<UserDefinition>,
}

/// MCP 全局配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpGlobalConfig {
    /// MCP 端点统一前缀,默认 `/mcp-servers`。
    #[serde(default = "default_mcp_path_prefix")]
    pub path_prefix: String,
    /// SSE 端点形态:合并(默认)或分离(兼容退路,见设计文档 §5.4)。
    #[serde(default)]
    pub sse_endpoint_mode: crate::mcp::SseEndpointMode,
    /// 全局 MCP 限流、熔断等治理插件。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginDefinition>,
    /// MCP 上游响应体缓冲上限(字节),超过则截断并返回 isError,防 OOM。默认 16MB。
    #[serde(default = "default_response_buffer_limit")]
    pub response_buffer_limit: usize,
}

impl McpGlobalConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

fn is_default_mcp_config(config: &McpGlobalConfig) -> bool {
    config.is_default()
}

impl Default for McpGlobalConfig {
    fn default() -> Self {
        Self {
            path_prefix: default_mcp_path_prefix(),
            sse_endpoint_mode: Default::default(),
            plugins: Vec::new(),
            response_buffer_limit: default_response_buffer_limit(),
        }
    }
}

/// MCP 上游响应体默认缓冲上限 (16MB)
pub const DEFAULT_MCP_RESPONSE_BUFFER_LIMIT: usize = 16 * 1024 * 1024;

/// Inline OpenAPI 规范文本最大限制 (8MB)
pub const MAX_OPENAPI_INLINE_CONTENT_SIZE: usize = 8 * 1024 * 1024;

fn default_mcp_path_prefix() -> String {
    crate::mcp::DEFAULT_PATH_PREFIX.to_string()
}

fn default_response_buffer_limit() -> usize {
    DEFAULT_MCP_RESPONSE_BUFFER_LIMIT
}

/// 单个 MCP 服务的配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServiceConfig {
    /// 服务唯一标识,即路径参数 `{service_name}` 的值。
    /// 不得为保留字(`sse`/`messages`),校验见 [`DynamicConfig::validate`]。
    pub id: String,
    /// 是否启用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 描述信息。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// MCP 端点基础路径(可选,默认 `{path_prefix}/{id}`)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_path: Option<String>,
    /// OpenAPI 规范来源,自动生成 MCP 工具。
    pub openapi: OpenapiConfig,
    /// tools/call 转发的上游(复用 Galax 服务发现 + LB,如 petstore-service。支持裸名或带 lb:// 前缀)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

fn default_enabled() -> bool {
    true
}

/// OpenAPI 规范来源与工具过滤配置,详见设计文档 §4.3。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenapiConfig {
    /// OpenAPI 规范来源(本地文件或远程 URL)。
    pub source: OpenapiLocation,
    /// 白名单:只暴露指定 operationId。为空时不限。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// 黑名单:排除指定 operationId。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// OpenAPI 规范来源。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OpenapiLocation {
    /// 本地文件路径。
    Local { path: String },
    /// 远程 URL,支持定期拉取刷新。
    Remote {
        url: String,
        /// 刷新间隔(秒),默认 0(禁用定时后台刷新);设置为 >0 时表示按间隔定时刷新。
        #[serde(default = "default_refresh_interval")]
        refresh_interval: u64,
    },
    /// 内联 OpenAPI 规范内容 (JSON 或 YAML 文本)。
    Inline { content: String },
}

fn default_refresh_interval() -> u64 {
    0
}

// ==================== 语义校验 ====================
//
// validate() 原为 galax-config 中 DynamicConfigExt trait 的扩展方法,现下沉为本 crate 的
// inherent method:ConfigStore(crate::store)的写路径需要在落盘前校验,galax-common
// 不能反向依赖 galax-config。DynamicConfigExt trait 已移除,YAML 解析入口改为
// galax-config 中的自由函数 parse_dynamic_config(依赖 serde_yaml,不下沉到本 crate)。
//
// 校验按「实体级 / 跨实体」两层拆分:实体级子集(如 [`validate_route_entity`])不依赖
// 全量配置,可供未来的行级 CRUD(数据库后端)复用;跨实体规则(唯一性、引用存在性、
// base_path 冲突)只在 [`DynamicConfig::validate`] 全量路径执行。

impl DynamicConfig {
    /// 校验配置语义(实体级规则 + 跨实体规则),全量校验唯一入口。
    ///
    /// 由各配置后端的 `ConfigStore::modify_all` 实现在闭包执行后、持久化前调用一次。
    pub fn validate(&self) -> Result<()> {
        validate_routes(&self.routes)?;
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
    // lb:// / lbs:// / lb:ws:// 等负载均衡前缀后必须跟服务名:
    // 空服务名只有到请求期 select_lb_peer 才会失败(且无明确报错),
    // 配置期拒绝让错误在保存时即暴露。
    if let crate::upstream::UpstreamTarget::LoadBalance { service_name, .. } =
        crate::upstream::UpstreamTarget::parse(&route.uri)
    {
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
    if let crate::upstream::UpstreamTarget::Direct { host, .. } =
        crate::upstream::UpstreamTarget::parse(&route.uri)
    {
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
    if crate::mcp::RESERVED_SERVICE_NAMES.contains(&mcp_service.id.as_str()) {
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
        // 而非推迟到运行时 tools/call 的 upstream_peer 失败(问题 10)。
        if let Some(upstream) = &svc.upstream {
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

    // base_path 冲突检测:不得与 path_prefix 相同,不得**位于 path_prefix 之下**,
    // 不得互相重复或互为前缀——否则 match_endpoint_custom 先遍历自定义 base_path
    // 再降级默认规则,位于 prefix 之下的 base_path 会遮蔽其他服务的默认端点
    // (如 base_path=/mcp-servers/foo 抢先匹配服务 foo 的 /mcp-servers/foo)。
    // 具体规则抽为下方两个 pub 函数,与 MySQL 行级 CRUD 共用,避免逻辑漂移。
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
/// 无分配实现:`format!("{b}/")` 的前缀关系等价于「a 以 b 开头且 b.len() 处字符是 /」。
fn is_path_prefix_with_slash(a: &str, b: &str) -> bool {
    a.starts_with(b) && a.as_bytes().get(b.len()) == Some(&b'/')
}

/// 跨实体服务发现源校验:id 非空 + id 唯一 + Nacos server_addr 非空。
///
/// 配置文件直接编辑的 discovery 源此前绕过校验,推迟到运行期 build 才报错;
/// 纳入 validate 使配置笔误在落盘/启动期即暴露。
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
/// 抽出供 MySQL 行级 CRUD 复用——行级写入不得制造 File 后端存不进去的非法配置。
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
    // 与其他源类型一致:Eureka 空 service_urls 会贡献零实例且无可寻址地址,
    // 配置期拒绝(旧实现仅 Dns/Static/Nacos 有分支,Eureka 空表静默通过)。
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
/// 不引入 argon2 依赖;真正的 PHC 解析由控制台 `verify_password` 兜底,
/// 此处仅拦截空串与明显非 argon2 哈希(如误填的明文密码)。
fn is_valid_phc(phc: &str) -> bool {
    phc.starts_with("$argon2") && phc.matches('$').count() >= 2
}

/// 跨实体用户校验:username 格式 + 唯一性 + 至少一个 admin + password_hash 非空。
fn validate_users(users: &[UserDefinition]) -> Result<()> {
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
        // 重名检测大小写不敏感:与控制台 create_user 的 eq_ignore_ascii_case 一致,
        // 防止 File/MySQL 全量写路径允许 Admin 与 admin 并存导致三后端行为分叉。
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveryConfig;

    fn static_src(id: &str) -> DiscoveryConfig {
        DiscoveryConfig::Static {
            id: id.to_string(),
            services: [("svc".to_string(), Vec::new())].into_iter().collect(),
        }
    }

    fn nacos_src(id: &str, server_addr: &str) -> DiscoveryConfig {
        DiscoveryConfig::Nacos {
            id: id.to_string(),
            server_addr: server_addr.to_string(),
            namespace: None,
            group: None,
            username: None,
            password: None,
        }
    }

    #[test]
    fn empty_sources_ok() {
        assert!(validate_discovery_sources(&[]).is_ok());
    }

    #[test]
    fn valid_mixed_sources_ok() {
        let sources = vec![static_src("s1"), nacos_src("n1", "127.0.0.1:8848")];
        assert!(validate_discovery_sources(&sources).is_ok());
    }

    #[test]
    fn empty_id_rejected() {
        let sources = vec![static_src("")];
        let err = validate_discovery_sources(&sources)
            .unwrap_err()
            .to_string();
        assert!(err.contains("不能为空"), "实际: {}", err);
    }

    #[test]
    fn duplicate_id_rejected() {
        let sources = vec![static_src("dup"), nacos_src("dup", "127.0.0.1:8848")];
        let err = validate_discovery_sources(&sources)
            .unwrap_err()
            .to_string();
        assert!(err.contains("重复"), "实际: {}", err);
    }

    #[test]
    fn empty_nacos_server_addr_rejected() {
        let sources = vec![nacos_src("n1", "  ")];
        let err = validate_discovery_sources(&sources)
            .unwrap_err()
            .to_string();
        assert!(err.contains("server_addr"), "实际: {}", err);
    }

    fn dns_src(id: &str, service_name: &str, domain: &str) -> DiscoveryConfig {
        DiscoveryConfig::Dns {
            id: id.to_string(),
            service_name: service_name.to_string(),
            domain: domain.to_string(),
            port: Some(8080),
            resolve_interval_secs: 30,
            ip_version: "ipv4".to_string(),
        }
    }

    #[test]
    fn valid_dns_source_ok() {
        let sources = vec![dns_src("d1", "my-api", "api.example.com")];
        assert!(validate_discovery_sources(&sources).is_ok());
    }

    #[test]
    fn empty_dns_domain_rejected() {
        let sources = vec![dns_src("d1", "my-api", "  ")];
        let err = validate_discovery_sources(&sources)
            .unwrap_err()
            .to_string();
        assert!(err.contains("domain"), "实际: {}", err);
    }

    #[test]
    fn empty_dns_service_name_rejected() {
        let sources = vec![dns_src("d1", "  ", "api.example.com")];
        let err = validate_discovery_sources(&sources)
            .unwrap_err()
            .to_string();
        assert!(err.contains("service_name"), "实际: {}", err);
    }

    #[test]
    fn invalid_dns_ip_version_rejected() {
        let mut src = dns_src("d1", "my-api", "api.example.com");
        if let DiscoveryConfig::Dns { ip_version, .. } = &mut src {
            *ip_version = "ipv5".to_string();
        }
        let err = validate_discovery_sources(&[src]).unwrap_err().to_string();
        assert!(err.contains("ip_version"), "实际: {}", err);
    }

    #[test]
    fn default_mcp_config_skipped_in_serialization() {
        let config = DynamicConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            !json.contains("\"mcp\":"),
            "默认 MCP 配置不应出现在 JSON 中: {}",
            json
        );

        let parsed: DynamicConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.mcp, McpGlobalConfig::default());
    }

    #[test]
    fn modified_mcp_config_serialized() {
        let mut config = DynamicConfig::default();
        config.mcp.path_prefix = "/custom-mcp".to_string();
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            json.contains("\"mcp\":"),
            "修改后的 MCP 配置必须包含在 JSON 中"
        );
        assert!(json.contains("\"path_prefix\":\"/custom-mcp\""));

        let parsed: DynamicConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.mcp.path_prefix, "/custom-mcp");
    }

    /// 构造测试用 UserDefinition。
    fn user(name: &str, role: UserRole, phc: &str) -> UserDefinition {
        UserDefinition {
            username: name.to_string(),
            role,
            password_hash: phc.to_string(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn is_valid_phc_accepts_argon2_prefix() {
        // 合法 PHC
        assert!(is_valid_phc("$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$hGFhZG"));
        // 宽松:算法段 + 至少一段后续(测试占位值也能通过)
        assert!(is_valid_phc("$argon2id$test"));
        // 非法:空、明文、仅算法段
        assert!(!is_valid_phc(""));
        assert!(!is_valid_phc("plaintext-password"));
        assert!(!is_valid_phc("$argon2id"));
    }

    #[test]
    fn validate_users_requires_at_least_one_admin() {
        // 空列表合法(未初始化状态)
        assert!(validate_users(&[]).is_ok());
        // 单 admin 合法
        assert!(validate_users(&[user("admin", UserRole::Admin, "$argon2id$v=19$x$s")]).is_ok());
        // 非空但无 admin -> 拒绝
        let err = validate_users(&[user("user1", UserRole::User, "$argon2id$v=19$x$s")])
            .expect_err("非空用户列表无 admin 应拒绝");
        assert!(format!("{err:?}").contains("admin"), "实际: {err:?}");
        // 重复 username -> 拒绝
        let err = validate_users(&[
            user("admin", UserRole::Admin, "$argon2id$v=19$x$s"),
            user("admin", UserRole::User, "$argon2id$v=19$y$s"),
        ])
        .expect_err("重复用户名应拒绝");
        assert!(format!("{err:?}").contains("重复"), "实际: {err:?}");
    }

    #[test]
    fn validate_users_rejects_bad_password_hash() {
        // 空 password_hash -> 拒绝
        let err = validate_users(&[user("admin", UserRole::Admin, "")])
            .expect_err("空 password_hash 应拒绝");
        assert!(
            format!("{err:?}").contains("password_hash"),
            "实际: {err:?}"
        );
        // 非 argon2 前缀(如误填明文) -> 拒绝
        let err = validate_users(&[user("admin", UserRole::Admin, "plaintext123")])
            .expect_err("非 argon2 的 password_hash 应拒绝");
        assert!(format!("{err:?}").contains("argon2"), "实际: {err:?}");
    }

    /// 构造测试用 MCP 配置:path_prefix 可任意指定。
    fn mcp_with_prefix(prefix: &str) -> DynamicConfig {
        let mut config = DynamicConfig::default();
        config.mcp.path_prefix = prefix.to_string();
        config
    }

    #[test]
    fn validate_rejects_bad_mcp_path_prefix() {
        // 空串:strip_prefix("") 恒成功,任意单段路径都被当作 MCP 端点,遮蔽自身路由
        let err = mcp_with_prefix("")
            .validate()
            .expect_err("空 path_prefix 应拒绝");
        assert!(format!("{err:?}").contains("不能为空"), "实际: {err:?}");
        // 无前导斜杠:所有 /mcp-servers/... 请求 NoMatch,MCP 全量 404
        let err = mcp_with_prefix("mcp-servers")
            .validate()
            .expect_err("无前导斜杠的 path_prefix 应拒绝");
        assert!(format!("{err:?}").contains("/ 开头"), "实际: {err:?}");
        // 结尾斜杠(非根):前缀拼接产生双斜杠
        let err = mcp_with_prefix("/mcp/")
            .validate()
            .expect_err("结尾斜杠应拒绝");
        assert!(format!("{err:?}").contains("/ 结尾"), "实际: {err:?}");
        // 合法前缀(含根 "/")通过
        assert!(mcp_with_prefix("/").validate().is_ok());
        assert!(mcp_with_prefix("/mcp").validate().is_ok());
    }

    /// 回归:未识别的 uri scheme(如 ftp://x)必须在配置期拒绝——
    /// parse 会把它静默当作 http 直连且 scheme 残留在 host 中,
    /// 请求期产生难排查的连接错误。
    #[test]
    fn validate_route_entity_rejects_unknown_scheme() {
        use crate::route::RouteDefinition;

        // 已知 scheme 全部通过
        for uri in [
            "lb://user-service",
            "lbs://secure-svc",
            "http://127.0.0.1:8080",
            "https://api.example.com",
            "ws://backend:8080",
            "127.0.0.1:8080", // 裸地址
        ] {
            let mut def = RouteDefinition::new("r", uri);
            def.predicates.path = Some(vec!["/x/**".to_string()]);
            assert!(
                validate_route_entity(&def).is_ok(),
                "合法 uri [{}] 应通过",
                uri
            );
        }

        // 未识别 scheme 拒绝
        for uri in ["ftp://x", "grpc://svc", "file:///tmp/a"] {
            let mut def = RouteDefinition::new("r", uri);
            def.predicates.path = Some(vec!["/x/**".to_string()]);
            let err =
                validate_route_entity(&def).expect_err(&format!("未识别 scheme [{}] 应拒绝", uri));
            assert!(
                format!("{err:?}").contains("未识别的 scheme"),
                "错误信息应指明 scheme 问题,实际: {err:?}"
            );
        }
    }
}
