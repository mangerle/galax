//! 管理端分领域存储契约与组合 facade。
//!
//! 将原先混合用户、审计、登录限流与节点注册的单一接口按领域拆分为四个窄接口；
//! [`AdminStore`] 仅作为组合 facade 供装配层统一持有与向上转型，业务服务按需依赖
//! 最小领域接口，降低变更耦合与测试替身实现成本。

use async_trait::async_trait;

use crate::models::{UserDefinition, UserRole};

use super::{AdminResult, AuditLogEntry, NewAuditLog, NodeRecord, NodeRegistration};

/// 用户账号存储契约。
#[async_trait]
pub(crate) trait UserStore: Send + Sync {
    async fn setup_initialized(&self) -> AdminResult<bool>;
    async fn list_users(&self) -> AdminResult<Vec<UserDefinition>>;
    async fn find_user(&self, username: &str) -> AdminResult<Option<UserDefinition>>;
    async fn create_user(
        &self,
        username: &str,
        role: UserRole,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()>;
    async fn update_user(
        &self,
        username: &str,
        password_hash: Option<&str>,
        role: Option<UserRole>,
        now: i64,
    ) -> AdminResult<()>;
    async fn delete_user(&self, username: &str) -> AdminResult<()>;
    async fn initialize_admin(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()>;
    async fn change_own_password(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> AdminResult<()>;
    /// 递增用户令牌版本号，立即撤销该用户所有既有会话 JWT（用于主动登出）。
    async fn revoke_tokens(&self, username: &str, now: i64) -> AdminResult<()>;
}

/// 登录失败共享限流存储契约。
#[async_trait]
pub(crate) trait LoginLimitStore: Send + Sync {
    async fn is_login_limited(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> AdminResult<bool>;
    async fn record_login_failure(
        &self,
        username: &str,
        ip: Option<&str>,
        now: i64,
    ) -> AdminResult<()>;
    /// 登录成功后仅清除该账号的用户名维度失败计数；IP 维度失败计数保留至自然过期，
    /// 防止攻击者用任一合法账号登录成功即重置整条 IP 的失败记录。
    async fn clear_username_login_failures(&self, username: &str) -> AdminResult<()>;
}

/// 审计日志存储契约。
#[async_trait]
pub(crate) trait AuditLogStore: Send + Sync {
    async fn record_audit(&self, entry: NewAuditLog) -> AdminResult<()>;
    /// 按 id 倒序查询审计日志；`before_id` 为游标分页上界（仅返回更早记录）。
    async fn list_audit_logs(
        &self,
        limit: u32,
        username: Option<&str>,
        before_id: Option<i64>,
    ) -> AdminResult<Vec<AuditLogEntry>>;
    /// 删除创建时间早于 `cutoff` 的过期审计日志，返回删除数量。
    async fn prune_audit_logs(&self, cutoff: i64) -> AdminResult<u64>;
}

/// 节点注册心跳存储契约。
#[async_trait]
pub(crate) trait NodeRegistryStore: Send + Sync {
    async fn upsert_node_heartbeat(
        &self,
        registration: NodeRegistration,
        now: i64,
    ) -> AdminResult<()>;
    async fn list_nodes(&self, now: i64) -> AdminResult<Vec<NodeRecord>>;
    /// 删除最后心跳时间早于 `cutoff` 的过期节点记录，返回删除数量。
    async fn prune_expired_nodes(&self, cutoff: i64) -> AdminResult<u64>;
}

/// 管理端存储组合 facade：仅用于装配层聚合四个领域实现并向上转型为窄接口。
pub(crate) trait AdminStore:
    UserStore + LoginLimitStore + AuditLogStore + NodeRegistryStore + Send + Sync
{
}

impl<T> AdminStore for T where
    T: UserStore + LoginLimitStore + AuditLogStore + NodeRegistryStore + Send + Sync
{
}
