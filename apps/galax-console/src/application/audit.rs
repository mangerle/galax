//! 控制台审计日志应用服务，隔离 HTTP handler 与管理端存储契约。

use std::sync::Arc;

use crate::admin::{AdminError, AdminResult, AuditLogStore};
pub(crate) use crate::admin::{AuditLogEntry, AuditLogFilter, AuditStatusFilter, NewAuditLog};

const ALLOWED_AUDIT_METHODS: &[&str] = &["POST", "PUT", "DELETE", "PATCH"];

/// 控制台审计日志应用服务。
#[derive(Clone)]
pub(crate) struct AuditApplication {
    store: Arc<dyn AuditLogStore>,
}

impl AuditApplication {
    pub(crate) fn new(store: Arc<dyn AuditLogStore>) -> Self {
        Self { store }
    }

    /// 查询管理端操作审计日志（统一校验游标、时间区间与筛选字段合法性）。
    pub(crate) async fn list(&self, filter: AuditLogFilter) -> AdminResult<Vec<AuditLogEntry>> {
        let normalized = normalize_audit_filter(filter)?;
        self.store.list_audit_logs(&normalized).await
    }

    /// best-effort 写入管理端审计日志：失败仅记录告警，不中断主请求响应。
    pub(crate) async fn record_best_effort(&self, entry: NewAuditLog) {
        if let Err(error) = self.store.record_audit(entry).await {
            log::warn!("写入管理端审计日志失败: {error}");
        }
    }
}

/// 规范化并校验审计日志查询条件，防止非法参数或异常时间区间下传存储层。
fn normalize_audit_filter(mut filter: AuditLogFilter) -> AdminResult<AuditLogFilter> {
    if filter.before_id.is_some_and(|id| id <= 0) {
        return Err(AdminError::Validation("before_id 必须为正整数".to_string()));
    }
    if filter.start_at.is_some_and(|ts| ts < 0) || filter.end_at.is_some_and(|ts| ts < 0) {
        return Err(AdminError::Validation("时间参数不能为负数".to_string()));
    }
    if let (Some(start), Some(end)) = (filter.start_at, filter.end_at)
        && start > end
    {
        return Err(AdminError::Validation(
            "开始时间不能晚于结束时间".to_string(),
        ));
    }
    filter.username = normalize_trimmed_opt(filter.username, 64, "username")?;
    filter.action = normalize_trimmed_opt(filter.action, 128, "action")?;
    filter.method = normalize_method(filter.method)?;
    if filter.limit == 0 {
        filter.limit = 100;
    }
    Ok(filter)
}

fn normalize_trimmed_opt(
    raw: Option<String>,
    max_chars: usize,
    field: &str,
) -> AdminResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_chars {
        return Err(AdminError::Validation(format!(
            "{field} 长度不能超过 {max_chars} 个字符"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn normalize_method(raw: Option<String>) -> AdminResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let upper = trimmed.to_ascii_uppercase();
    if !ALLOWED_AUDIT_METHODS.contains(&upper.as_str()) {
        return Err(AdminError::Validation(
            "method 仅支持 POST、PUT、DELETE 或 PATCH".to_string(),
        ));
    }
    Ok(Some(upper))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::memory::MemoryAdminStore;

    #[test]
    fn normalize_audit_filter_accepts_and_sanitizes_valid_inputs() {
        let normalized = normalize_audit_filter(AuditLogFilter {
            limit: 0,
            username: Some("  Admin ".to_string()),
            action: Some(" config_change ".to_string()),
            method: Some(" post ".to_string()),
            status: Some(AuditStatusFilter::Success),
            start_at: Some(100),
            end_at: Some(200),
            before_id: Some(10),
        })
        .expect("合法筛选条件应通过校验");

        assert_eq!(normalized.limit, 100);
        assert_eq!(normalized.username.as_deref(), Some("Admin"));
        assert_eq!(normalized.action.as_deref(), Some("config_change"));
        assert_eq!(normalized.method.as_deref(), Some("POST"));
        assert_eq!(normalized.status, Some(AuditStatusFilter::Success));
        assert_eq!(normalized.start_at, Some(100));
        assert_eq!(normalized.end_at, Some(200));
        assert_eq!(normalized.before_id, Some(10));
    }

    #[test]
    fn normalize_audit_filter_rejects_invalid_inputs() {
        assert!(
            normalize_audit_filter(AuditLogFilter {
                before_id: Some(0),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                start_at: Some(-1),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                end_at: Some(-5),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                start_at: Some(300),
                end_at: Some(200),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                method: Some("GET".to_string()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                username: Some("a".repeat(65)),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            normalize_audit_filter(AuditLogFilter {
                action: Some("a".repeat(129)),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn list_filters_empty_blank_values_cleanly() {
        let store = Arc::new(MemoryAdminStore::new());
        let app = AuditApplication::new(store.clone());
        app.record_best_effort(NewAuditLog {
            username: "admin".to_string(),
            action: "config_change:POST".to_string(),
            method: "POST".to_string(),
            path: "/api/routes".to_string(),
            status_code: 201,
            detail: String::new(),
            created_at: 50,
        })
        .await;
        let rows = app
            .list(AuditLogFilter {
                limit: 10,
                username: Some("   ".to_string()),
                action: Some("".to_string()),
                method: Some("  ".to_string()),
                ..Default::default()
            })
            .await
            .expect("空白筛选项应视为未过滤");
        assert_eq!(rows.len(), 1);
    }
}
