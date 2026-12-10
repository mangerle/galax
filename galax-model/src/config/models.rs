use crate::discovery::DiscoveryConfig;
use crate::mcp::{DEFAULT_PATH_PREFIX, SseEndpointMode};
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter, Result as FmtResult};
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
    /// 私钥 PEM 文件路径或内容
    pub key: String,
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
#[serde(deny_unknown_fields)]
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
impl Debug for UserDefinition {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("UserDefinition")
            .field("username", &self.username)
            .field("role", &self.role)
            .field("password_hash", &"******")
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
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
}

/// 管理面配置。
///
/// 当前仅有控制台用户；后续控制台专属配置继续收敛到该类型，避免与运行时配置
/// 共享变更、校验和快照生命周期。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    /// 控制台用户列表(随动态配置热更新)。
    /// 为空表示未初始化,控制台进入首次引导流程(见 docs/console_auth_design.md)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<UserDefinition>,
}

/// 动态配置文档聚合。
///
/// 数据面与管理面共享同一个持久化文档和版本，但通过内部 `Arc` 分别持有两个配置
/// 域。MCP、路由构建等数据面消费者只能取得 [`RuntimeConfig`] 快照；控制台只能通过
/// [`DynamicConfig::admin`] / [`DynamicConfig::admin_mut`] 修改管理面状态。
///
/// `serde(flatten)` 保持现有 YAML/JSON 的扁平字段格式，因此无需迁移已有配置仓库。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicConfig {
    #[serde(flatten)]
    runtime: Arc<RuntimeConfig>,
    #[serde(flatten)]
    admin: Arc<AdminConfig>,
}

impl DynamicConfig {
    /// 使用两个配置域构造聚合配置。
    pub fn new(runtime: RuntimeConfig, admin: AdminConfig) -> Self {
        Self {
            runtime: Arc::new(runtime),
            admin: Arc::new(admin),
        }
    }

    /// 使用运行时配置构造聚合配置，管理面配置为空。
    pub fn from_runtime(runtime: RuntimeConfig) -> Self {
        Self::new(runtime, AdminConfig::default())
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

    /// 读取管理面配置。
    pub fn admin(&self) -> &AdminConfig {
        &self.admin
    }

    /// 以写时复制方式获取可变的管理面配置。
    pub fn admin_mut(&mut self) -> &mut AdminConfig {
        Arc::make_mut(&mut self.admin)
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
