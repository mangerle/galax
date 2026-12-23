//! 管理端独立存储库（与配置中心完全解耦）。
//!
//! 管理端数据库只保存控制台自身数据：用户账号、审计日志、共享登录失败限流与
//! 节点注册心跳。网关动态配置仍由 `galax-config::ConfigRuntime` 负责，两者不共享
//! 连接、表或事务。

use serde::{Deserialize, Serialize};

use crate::models::UserRole;

pub(crate) mod error;
#[cfg(test)]
pub(crate) mod memory;
pub(crate) mod mysql;
mod traits;

pub(crate) use error::{AdminError, AdminResult};
pub(crate) use mysql::MysqlAdminStore;
pub(crate) use traits::{AdminStore, AuditLogStore, LoginLimitStore, NodeRegistryStore, UserStore};

/// 登录失败限流统计窗口（秒）。
pub(crate) const LOGIN_WINDOW_SECS: i64 = 300;
/// 用户名维度登录失败阈值（窗口内）。
pub(crate) const USERNAME_MAX_FAILURES: i64 = 30;
/// IP 维度登录失败阈值（窗口内）。
pub(crate) const IP_MAX_FAILURES: i64 = 20;

/// 节点在线判定窗口（秒）：最近一次心跳在该窗口内视为在线。
pub(crate) const NODE_ONLINE_TTL_SECS: i64 = 30;
/// 节点离线后记录保留时长（秒）：超过后由后台清理任务删除。
pub(crate) const NODE_EXPIRE_AFTER_SECS: i64 = 300;
/// 过期节点清理任务执行周期（秒）。
pub(crate) const NODE_PRUNE_INTERVAL_SECS: u64 = 60;
/// 审计日志保留时长（秒）：默认保留 90 天，超期记录由后台任务清理。
pub(crate) const AUDIT_RETENTION_SECS: i64 = 90 * 24 * 60 * 60;
/// 审计日志保留期清理任务执行周期（秒）。
pub(crate) const AUDIT_PRUNE_INTERVAL_SECS: u64 = 60 * 60;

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

/// 审计日志执行结果过滤分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuditStatusFilter {
    /// HTTP 状态码 `< 400`。
    Success,
    /// HTTP 状态码 `>= 400`。
    Failed,
}

/// 审计日志多维查询过滤条件（收敛参数，避免查询方法入参膨胀）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AuditLogFilter {
    pub(crate) limit: u32,
    pub(crate) username: Option<String>,
    pub(crate) action: Option<String>,
    pub(crate) method: Option<String>,
    pub(crate) status: Option<AuditStatusFilter>,
    pub(crate) start_at: Option<i64>,
    pub(crate) end_at: Option<i64>,
    pub(crate) before_id: Option<i64>,
}

/// 支持按前缀分类筛选的审计动作白名单，避免任意前缀匹配引发意外全表扫描或语义漂移。
const AUDIT_ACTION_CATEGORIES: &[&str] = &[
    "config_change",
    "user_management",
    "user_self_service",
    "session",
];

/// 判断过滤动作是否为受控的分类前缀键。
pub(crate) fn is_audit_action_category(action: &str) -> bool {
    AUDIT_ACTION_CATEGORIES.contains(&action)
}

/// 判定单条审计日志的 `action` 是否匹配过滤条件（供内存实现与测试与 MySQL 保持语义一致）。
#[cfg(test)]
pub(crate) fn audit_action_matches(entry_action: &str, filter_action: &str) -> bool {
    if is_audit_action_category(filter_action) {
        entry_action == filter_action
            || entry_action
                .strip_prefix(filter_action)
                .is_some_and(|rest| rest.starts_with(':'))
    } else {
        entry_action == filter_action
    }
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
pub(crate) fn role_from_str(raw: &str) -> AdminResult<UserRole> {
    match raw {
        "admin" => Ok(UserRole::Admin),
        "user" => Ok(UserRole::User),
        other => Err(AdminError::Backend(format!(
            "未知的控制台用户角色: {other}"
        ))),
    }
}
