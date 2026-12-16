//! 控制台审计日志应用服务，隔离 HTTP handler 与管理端存储契约。

use std::sync::Arc;

use crate::admin::{AdminError, AdminResult, AuditLogStore};
pub(crate) use crate::admin::{AuditLogEntry, NewAuditLog};

/// 控制台审计日志应用服务。
#[derive(Clone)]
pub(crate) struct AuditApplication {
    store: Arc<dyn AuditLogStore>,
}

impl AuditApplication {
    pub(crate) fn new(store: Arc<dyn AuditLogStore>) -> Self {
        Self { store }
    }

    /// 查询管理端操作审计日志（支持游标分页上界合法性校验）。
    pub(crate) async fn list(
        &self,
        limit: u32,
        username: Option<&str>,
        before_id: Option<i64>,
    ) -> AdminResult<Vec<AuditLogEntry>> {
        if before_id.is_some_and(|id| id <= 0) {
            return Err(AdminError::Validation("before_id 必须为正整数".to_string()));
        }
        self.store.list_audit_logs(limit, username, before_id).await
    }

    /// best-effort 写入管理端审计日志：失败仅记录告警，不中断主请求响应。
    pub(crate) async fn record_best_effort(&self, entry: NewAuditLog) {
        if let Err(error) = self.store.record_audit(entry).await {
            log::warn!("写入管理端审计日志失败: {error}");
        }
    }
}
