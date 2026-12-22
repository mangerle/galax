use crate::discovery::DiscoveryConfig;
use crate::mcp::{DEFAULT_PATH_PREFIX, SseEndpointMode};
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::secret::SecretString;
use crate::service::ServiceConfig;
use crate::static_site::StaticSiteConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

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
#[serde(deny_unknown_fields)]
pub struct CertificateConfig {
    /// 证书唯一标识
    pub id: String,
    /// 证书 PEM 文件路径或内容
    pub cert: String,
    /// 私钥 PEM 文件路径或内容（使用 [`SecretString`] 防止派生 `Debug` 泄漏私钥明文）
    pub key: SecretString,
}

/// 下游客户端 mTLS 校验模式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuthMode {
    /// 不要求也不校验客户端证书（默认）。
    #[default]
    None,
    /// 可选校验：客户端提供证书时必须通过 CA 验签，未提供也放行。
    Optional,
    /// 强制校验：客户端必须提供由受信 CA 签发的合法证书。
    Required,
}

/// 域名级下游客户端 mTLS 双向认证配置（支持按 SNI 域名独立开启）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DomainClientAuthConfig {
    /// 校验模式（默认 `none`）。
    #[serde(default)]
    pub mode: ClientAuthMode,
    /// 受信客户端 CA 根证书 PEM 文件路径或内联 PEM 内容（支持多证书 Bundle）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    /// 证书链最大校验深度（可选，未配置时使用 OpenSSL 默认值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_depth: Option<u32>,
    /// 是否向下游请求安全注入经过验证的 `X-SSL-Client-*` 身份头（默认 `true`）。
    #[serde(default = "default_enabled")]
    pub forward_headers: bool,
}

/// 动态域名配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DomainConfig {
    /// 域名，例如 "api.example.com" 或 "*.example.com"
    pub host: String,
    /// 绑定的证书唯一标识，为空表示不绑定证书（仅明文 HTTP）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_id: Option<String>,
    /// HTTPS 模式：关闭 / 开启 / 强制重定向
    #[serde(default)]
    pub https_mode: HttpsMode,
    /// 域名级下游客户端 mTLS 认证配置（可选，按 SNI 域名粒度独立生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_auth: Option<DomainClientAuthConfig>,
}

/// 数据面运行时配置。
///
/// 该类型只包含代理请求热路径可以观察到的配置。管理面用户、控制台状态不得进入
/// 该类型，从类型边界上防止管理数据泄漏到数据面快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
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
    /// 静态资源站点列表，路由通过 `static://<site-id>` 引用，详见 docs/static_site_design.md。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_sites: Vec<StaticSiteConfig>,
    /// ACME HTTP-01 临时挑战令牌映射（`token -> key_authorization`），由控制面签发/续签期间下发。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acme_http_challenges: BTreeMap<String, String>,
    /// 原生 L4 TCP / TLS SNI 透传路由列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub l4_routes: Vec<crate::L4RouteDefinition>,
    /// HTTP/JSON ↔ gRPC 自动转码服务列表（支持 Unary 与 Server Streaming 转 SSE）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grpc_transcode_services: Vec<crate::GrpcTranscodeServiceConfig>,
}

/// 动态配置文档聚合。
///
/// 动态配置仓库只承载网关运行时配置；管理端用户、审计、限流与节点注册等数据
/// 由独立的管理端数据库持久化，不再进入本快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicConfig {
    #[serde(flatten)]
    runtime: Arc<RuntimeConfig>,
}

impl DynamicConfig {
    /// 使用运行时配置构造动态配置快照。
    pub fn from_runtime(runtime: RuntimeConfig) -> Self {
        Self {
            runtime: Arc::new(runtime),
        }
    }

    /// 读取数据面运行时配置。
    pub fn runtime(&self) -> &RuntimeConfig {
        &self.runtime
    }

    /// 获取可低成本共享的数据面运行时配置快照。
    pub fn runtime_snapshot(&self) -> Arc<RuntimeConfig> {
        self.runtime.clone()
    }

    /// 以写时复制方式获取可变的运行时配置。
    pub fn runtime_mut(&mut self) -> &mut RuntimeConfig {
        Arc::make_mut(&mut self.runtime)
    }
}

impl Deref for DynamicConfig {
    type Target = RuntimeConfig;

    fn deref(&self) -> &Self::Target {
        self.runtime()
    }
}

impl DerefMut for DynamicConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.runtime_mut()
    }
}

/// MCP 全局配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpGlobalConfig {
    /// MCP 端点统一前缀,默认 `/mcp-servers`。
    #[serde(default = "default_mcp_path_prefix")]
    pub path_prefix: String,
    /// SSE 端点形态:合并(默认)或分离(兼容退路,见设计文档 §5.4)。
    #[serde(default)]
    pub sse_endpoint_mode: SseEndpointMode,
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
    DEFAULT_PATH_PREFIX.to_string()
}

fn default_response_buffer_limit() -> usize {
    DEFAULT_MCP_RESPONSE_BUFFER_LIMIT
}

/// 单个 MCP 服务的配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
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
    /// 工具粒度 RBAC 权限控制、调用限流与审计治理策略。
    #[serde(default, skip_serializing_if = "McpToolGovernanceConfig::is_default")]
    pub tool_governance: McpToolGovernanceConfig,
}

/// MCP 工具级治理配置（RBAC 权限控制、工具级令牌桶限流与审计开关）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpToolGovernanceConfig {
    /// 携带调用方角色的请求头名称，默认 `X-Mcp-Role`（支持逗号分隔多角色）。
    #[serde(default = "default_mcp_role_header")]
    pub role_header: String,
    /// 携带调用方唯一标识的请求头名称，默认 `X-Mcp-Caller`（用于按调用方限流与审计）。
    #[serde(default = "default_mcp_caller_header")]
    pub caller_header: String,
    /// 工具粒度 RBAC 规则列表（支持精确工具名、前缀通配 `prefix*` 与全局 `*`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rbac: Vec<McpToolRbacRule>,
    /// 工具粒度限流规则列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rate_limits: Vec<McpToolRateLimitRule>,
    /// 是否输出工具调用中文结构化审计日志（关联 W3C `trace_id`），默认 true。
    #[serde(default = "default_enabled")]
    pub audit_enabled: bool,
}

impl Default for McpToolGovernanceConfig {
    fn default() -> Self {
        Self {
            role_header: default_mcp_role_header(),
            caller_header: default_mcp_caller_header(),
            rbac: Vec::new(),
            rate_limits: Vec::new(),
            audit_enabled: true,
        }
    }
}

impl McpToolGovernanceConfig {
    /// 判断是否与默认配置完全一致，便于序列化时省略冗余段。
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// 单条 MCP 工具 RBAC 权限规则。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpToolRbacRule {
    /// 工具名匹配模式：精确名（如 `delete_order`）、前缀通配（如 `order_*`）或 `*`。
    pub tool_pattern: String,
    /// 允许调用的角色列表（大小写不敏感）。
    pub allowed_roles: Vec<String>,
}

/// 单条 MCP 工具限流规则（令牌桶）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpToolRateLimitRule {
    /// 工具名匹配模式：精确名、前缀通配 `prefix*` 或 `*`。
    pub tool_pattern: String,
    /// 突发令牌桶容量（须 > 0）。
    pub capacity: u32,
    /// 每秒令牌补充速率（须 > 0）。
    pub refill_per_sec: u32,
    /// 是否按调用方（`caller_header`）独立分桶限流，默认 false（全局按工具限流）。
    #[serde(default)]
    pub per_caller: bool,
}

fn default_mcp_role_header() -> String {
    "X-Mcp-Role".to_string()
}

fn default_mcp_caller_header() -> String {
    "X-Mcp-Caller".to_string()
}

fn default_enabled() -> bool {
    true
}

/// OpenAPI 规范来源与工具过滤配置,详见设计文档 §4.3。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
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
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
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
