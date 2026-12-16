//! 控制台管理端审计日志记录辅助。

use std::sync::Arc;

use crate::admin::{AuditLogStore, NewAuditLog};

/// best-effort 写入管理端审计日志：失败只记录告警，不影响主业务响应。
pub(crate) async fn record_audit_best_effort(store: &Arc<dyn AuditLogStore>, entry: NewAuditLog) {
    if let Err(error) = store.record_audit(entry).await {
        log::warn!("写入管理端审计日志失败: {error}");
    }
}

/// 将受保护写请求映射为审计动作分类（不记录请求体，避免敏感信息落库）。
pub(crate) fn audit_action_for_mutation(method: &str, path: &str) -> String {
    let category = if path.starts_with("/users") {
        "user_management"
    } else if path.starts_with("/user/") {
        "user_self_service"
    } else if path.starts_with("/session") {
        "session"
    } else {
        "config_change"
    };
    format!("{category}:{method}")
}
