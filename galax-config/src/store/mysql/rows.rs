use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::FromRow;
use sqlx::types::Json;

use galax_common::{
    CertificateConfig, DiscoveryConfig, DomainConfig, McpServiceConfig, OpenapiConfig,
    OpenapiLocation, PluginDefinition, RouteDefinition, ServiceConfig, UserDefinition,
};

/// 结构体序列化为 JSON 字符串,存入 TEXT 列。
pub(crate) fn to_json_text<T: Serialize>(value: &T, field: &str) -> Result<String> {
    serde_json::to_string(value).with_context(|| format!("序列化配置字段 {field} 失败"))
}

/// TEXT 列的 JSON 字符串还原为目标类型。
pub(crate) fn from_json_text<T: DeserializeOwned>(text: &str, field: &str) -> Result<T> {
    serde_json::from_str(text).with_context(|| format!("反序列化配置字段 {field} 失败"))
}

/// 枚举按其 serde 表示串存入 VARCHAR 列(与 YAML 配置共享 serde 映射,单一事实来源)。
pub(crate) fn enum_to_varchar<T: Serialize>(value: &T, field: &str) -> Result<String> {
    serde_json::to_value(value)
        .with_context(|| format!("序列化配置字段 {field} 失败"))?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("配置字段 {field} 的序列化结果不是字符串"))
}

/// VARCHAR 列值按 serde 映射规则解析回枚举。
pub(crate) fn varchar_to_enum<T: DeserializeOwned>(text: &str, field: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(text.to_string()))
        .with_context(|| format!("解析配置字段 {field} 的值 [{text}] 失败"))
}

/// 判断是否为外键违例错误。
pub(crate) fn is_fk_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err)
            if db_err.kind() == sqlx::error::ErrorKind::ForeignKeyViolation
    )
}

/// 路由行 ↔ [`RouteDefinition`] 映射。
#[derive(FromRow)]
pub(crate) struct RouteRow {
    pub(crate) id: String,
    pub(crate) uri: String,
    #[sqlx(default)]
    pub(crate) order: Option<i32>,
    pub(crate) predicates: String,
    pub(crate) plugins: String,
    pub(crate) strip_prefix: Option<i32>,
    pub(crate) strip_index: Option<i32>,
    pub(crate) timeout: Option<String>,
}

impl RouteRow {
    pub(crate) fn into_def(self) -> Result<RouteDefinition> {
        let predicates = serde_json::from_str(&self.predicates)
            .with_context(|| format!("反序列化路由 [{}] 的 predicates 字段失败", self.id))?;
        let plugins = serde_json::from_str(&self.plugins)
            .with_context(|| format!("反序列化路由 [{}] 的 plugins 字段失败", self.id))?;
        let strip_prefix = self
            .strip_prefix
            .map(usize::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_prefix 字段非法(负数)", self.id))?;
        let strip_index = self
            .strip_index
            .map(usize::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("路由 [{}] 的 strip_index 字段非法(负数)", self.id))?;
        let timeout = match &self.timeout {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化路由 [{}] 的 timeout 字段失败", self.id))?,
            ),
            None => None,
        };
        Ok(RouteDefinition {
            id: self.id,
            uri: self.uri,
            order: self.order.unwrap_or(0),
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            timeout,
        })
    }
}

/// 插件行(global_plugins / mcp_global_plugins 共用)↔ [`PluginDefinition`] 映射。
#[derive(FromRow)]
pub(crate) struct GlobalPluginRow {
    pub(crate) name: String,
    pub(crate) args: Option<String>,
    pub(crate) order: i32,
}

impl GlobalPluginRow {
    pub(crate) fn into_def(self) -> Result<PluginDefinition> {
        let args = match &self.args {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化插件 [{}] 的 args 字段失败", self.name))?,
            ),
            None => None,
        };
        Ok(PluginDefinition {
            name: self.name,
            args,
            order: self.order,
        })
    }
}

/// 服务行 ↔ [`ServiceConfig`] 映射。
#[derive(FromRow)]
pub(crate) struct ServiceRow {
    pub(crate) name: String,
    pub(crate) lb_policy: String,
    pub(crate) protocol: String,
    pub(crate) tls: bool,
    pub(crate) health_check: Option<String>,
    pub(crate) timeout: Option<String>,
}

impl ServiceRow {
    pub(crate) fn into_pair(self) -> Result<(String, ServiceConfig)> {
        let health_check = match &self.health_check {
            Some(s) => Some(serde_json::from_str(s).with_context(|| {
                format!("反序列化服务 [{}] 的 health_check 字段失败", self.name)
            })?),
            None => None,
        };
        let timeout = match &self.timeout {
            Some(s) => Some(
                serde_json::from_str(s)
                    .with_context(|| format!("反序列化服务 [{}] 的 timeout 字段失败", self.name))?,
            ),
            None => None,
        };
        let lb_policy = self.lb_policy.parse().map_err(|e: String| {
            anyhow::anyhow!("反序列化服务 [{}] 的 lb_policy 失败: {e}", self.name)
        })?;
        let service = ServiceConfig {
            lb_policy,
            protocol: varchar_to_enum(
                &self.protocol,
                &format!("services[{}].protocol", self.name),
            )?,
            tls: self.tls,
            health_check,
            timeout,
        };
        Ok((self.name, service))
    }
}

/// 证书行 ↔ [`CertificateConfig`] 映射。
#[derive(FromRow)]
pub(crate) struct CertificateRow {
    pub(crate) id: String,
    pub(crate) cert: String,
    pub(crate) key: String,
}

impl CertificateRow {
    pub(crate) fn into_def(self) -> Result<CertificateConfig> {
        Ok(CertificateConfig {
            id: self.id,
            cert: self.cert,
            key: self.key,
        })
    }
}

/// 域名行 ↔ [`DomainConfig`] 映射。
#[derive(FromRow)]
pub(crate) struct DomainRow {
    pub(crate) host: String,
    pub(crate) certificate_id: Option<String>,
    pub(crate) https_mode: String,
}

impl DomainRow {
    pub(crate) fn into_def(self) -> Result<DomainConfig> {
        Ok(DomainConfig {
            https_mode: varchar_to_enum(
                &self.https_mode,
                &format!("domains[{}].https_mode", self.host),
            )?,
            host: self.host,
            certificate_id: self.certificate_id,
        })
    }
}

/// MCP 全局配置单行 ↔ [`McpGlobalConfig`] 字段映射(`plugins` 来自 mcp_global_plugins 表)。
#[derive(FromRow)]
pub(crate) struct McpGlobalRow {
    pub(crate) path_prefix: String,
    pub(crate) sse_endpoint_mode: String,
    pub(crate) response_buffer_limit: i64,
}

/// MCP 服务行 ↔ [`McpServiceConfig`] 映射。
#[derive(FromRow)]
pub(crate) struct McpServiceRow {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    pub(crate) description: Option<String>,
    pub(crate) base_path: Option<String>,
    pub(crate) upstream: Option<String>,
    pub(crate) openapi_type: String,
    pub(crate) openapi_path: Option<String>,
    pub(crate) openapi_url: Option<String>,
    pub(crate) openapi_content: Option<String>,
    pub(crate) openapi_refresh: i32,
    pub(crate) openapi_include: String,
    pub(crate) openapi_exclude: String,
}

impl McpServiceRow {
    pub(crate) fn into_def(self) -> Result<McpServiceConfig> {
        let source = match self.openapi_type.as_str() {
            "local" => OpenapiLocation::Local {
                path: self.openapi_path.unwrap_or_default(),
            },
            "remote" => OpenapiLocation::Remote {
                url: self.openapi_url.unwrap_or_default(),
                refresh_interval: u64::try_from(self.openapi_refresh).map_err(|_| {
                    anyhow::anyhow!("MCP 服务 [{}] 的 openapi_refresh 字段非法(负数)", self.id)
                })?,
            },
            "inline" => OpenapiLocation::Inline {
                content: self.openapi_content.unwrap_or_default(),
            },
            other => bail!("MCP 服务 [{}] 的 openapi_type 未知: {other}", self.id),
        };
        Ok(McpServiceConfig {
            id: self.id,
            enabled: self.enabled,
            description: self.description,
            base_path: self.base_path,
            openapi: OpenapiConfig {
                source,
                include: from_json_text(&self.openapi_include, "mcp_services.openapi_include")?,
                exclude: from_json_text(&self.openapi_exclude, "mcp_services.openapi_exclude")?,
            },
            upstream: self.upstream,
        })
    }
}

/// discovery_sources 表行映射:id + config(完整 JSON,含 type tag)。
///
/// config 列是 MySQL 原生 JSON 类型,sqlx 的 String 解码不接受 JSON 列类型
/// (mismatched types),须用 `Json<T>` 包装解码;空表时零行不触发解码,首次
/// 写入数据后才会暴露,见 test_mysql_modify_all_roundtrip 回归用例。
#[derive(FromRow)]
pub(crate) struct DiscoverySourceRow {
    pub(crate) id: String,
    pub(crate) config: Json<serde_json::Value>,
}

impl DiscoverySourceRow {
    pub(crate) fn into_def(self) -> Result<DiscoveryConfig> {
        serde_json::from_value(self.config.0)
            .with_context(|| format!("反序列化发现源 [{}] 的 config 失败", self.id))
    }
}

/// 用户行 ↔ [`UserDefinition`] 映射。
#[derive(FromRow)]
pub(crate) struct UserRow {
    pub(crate) username: String,
    pub(crate) role: String,
    pub(crate) password_hash: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

impl UserRow {
    pub(crate) fn into_def(self) -> Result<UserDefinition> {
        Ok(UserDefinition {
            username: self.username,
            role: varchar_to_enum(&self.role, "users.role")?,
            password_hash: self.password_hash,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}
