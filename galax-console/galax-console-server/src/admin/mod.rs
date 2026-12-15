//! 管理端独立存储库（与配置中心完全解耦）。
//!
//! 管理端数据库只保存控制台自身数据：用户账号、审计日志、共享登录失败限流与
//! 节点注册心跳。网关动态配置仍由 `galax-config::ConfigStore` 负责，两者不共享
//! 连接、表或事务。

use async_trait::async_trait;
use galax_config::StoreError;
use serde::{Deserialize, Serialize};

use crate::models::{UserDefinition, UserRole};

#[cfg(test)]
pub(crate) mod memory;
pub(crate) mod mysql;

pub(crate) use mysql::MysqlAdminStore;

/// 节点在线判定窗口（秒）：最近一次心跳在该窗口内视为在线。
pub(crate) const NODE_ONLINE_TTL_SECS: i64 = 30;
/// 节点离线后记录保留时长（秒）：超过后由后台清理任务删除。
pub(crate) const NODE_EXPIRE_AFTER_SECS: i64 = 300;
/// 过期节点清理任务执行周期（秒）。
pub(crate) const NODE_PRUNE_INTERVAL_SECS: u64 = 60;

/// 新增审计日志记录。
#[derive(Debug, Clone)]
pub(crate) struct NewAuditLog {
    pub(crate) username: String,
    pub(crate) action: String,
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) status_code: i32,
    pub(crate) detail: String,
    pub(crate) created_at: i64,
}

/// 审计日志查询结果项。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogEntry {
    pub id: i64,
    pub username: String,
    pub action: String,
    pub method: String,
    pub path: String,
    pub status_code: i32,
    pub detail: String,
    pub created_at: i64,
}

/// 节点心跳上报载荷（节点配置不包含运行态查询地址）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHeartbeat {
    /// 节点上报的本机可达 IP（必填，不再回退控制台侧来源地址）
    #[serde(default)]
    pub ip: String,
    /// 节点业务监听端口（HTTP，未启用时用 TLS），控制台按 IP + 该端口生成节点标识
    #[serde(default)]
    pub service_port: u16,
    /// 节点 observability 监听端口，控制台按上报 IP + 该端口生成运行态查询地址
    #[serde(default)]
    pub observability_port: u16,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub metadata: String,
}

/// 节点注册记录写入参数（运行态查询地址由控制台推导后写入注册表）。
#[derive(Debug, Clone)]
pub(crate) struct NodeRegistration {
    pub(crate) node_id: String,
    pub(crate) api_url: String,
    pub(crate) version: String,
    pub(crate) started_at: i64,
    pub(crate) metadata: String,
}

/// 节点注册记录（含在线状态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRecord {
    pub node_id: String,
    pub api_url: String,
    pub version: String,
    pub started_at: i64,
    pub last_heartbeat_at: i64,
    pub metadata: String,
    pub online: bool,
}

/// 管理端存储抽象。
///
/// 生产实现为 [`MysqlAdminStore`]（独立 MySQL schema）；单元测试使用内存实现，
/// 保持相同的业务约束语义（最后管理员保护、原子初始化、窗口限流等）。
#[async_trait]
pub(crate) trait AdminStore: Send + Sync {
    async fn setup_initialized(&self) -> Result<bool, StoreError>;
    async fn list_users(&self) -> Result<Vec<UserDefinition>, StoreError>;
    async fn find_user(&self, username: &str) -> Result<Option<UserDefinition>, StoreError>;
    async fn create_user(
        &self,
        username: &str,
        role: UserRole,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError>;
    async fn update_user(
        &self,
        username: &str,
        password_hash: Option<&str>,
        role: Option<UserRole>,
        now: i64,
    ) -> Result<(), StoreError>;
    async fn delete_user(&self, username: &str) -> Result<(), StoreError>;
    async fn initialize_admin(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError>;
    async fn change_own_password(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> Result<(), StoreError>;

    async fn is_login_limited(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> Result<bool, StoreError>;
    async fn record_login_failure(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> Result<(), StoreError>;
    async fn clear_login_limits(&self, username: &str, ip: Option<&str>) -> Result<(), StoreError>;

    async fn record_audit(&self, entry: NewAuditLog) -> Result<(), StoreError>;
    async fn list_audit_logs(
        &self,
        limit: u32,
        username: Option<&str>,
    ) -> Result<Vec<AuditLogEntry>, StoreError>;

    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> Result<(), StoreError>;
    async fn list_nodes(&self, now: i64) -> Result<Vec<NodeRecord>, StoreError>;
    /// 删除最后心跳时间早于 `cutoff` 的过期节点记录，返回删除数量。
    async fn prune_expired_nodes(&self, cutoff: i64) -> Result<u64, StoreError>;
}

/// 用户名规范化（大小写不敏感匹配与索引键共用）。
pub(crate) fn normalize_username(username: &str) -> String {
    username.to_ascii_lowercase()
}

/// 角色字符串编码。
pub(crate) fn role_to_str(role: UserRole) -> &'static str {
    match role {
        UserRole::Admin => "admin",
        UserRole::User => "user",
    }
}

/// 角色字符串解码。
pub(crate) fn role_from_str(raw: &str) -> Result<UserRole, StoreError> {
    match raw {
        "admin" => Ok(UserRole::Admin),
        "user" => Ok(UserRole::User),
        other => Err(StoreError::Backend(format!(
            "未知的控制台用户角色: {other}"
        ))),
    }
}
