use axum::extract::{Query, State};
use serde::Deserialize;
use std::sync::Arc;

use super::common::*;
use crate::application::AuditLogEntry;
use crate::server::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct AuditLogQuery {
    pub limit: Option<u32>,
    pub username: Option<String>,
    /// 游标分页上界：仅返回 id 小于该值的更早日志记录。
    pub before_id: Option<i64>,
}

/// 查询管理端审计日志（默认最近 100 条，单次最多 500 条，支持按 id 游标向前翻页）。
pub async fn list_audit_logs_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuditLogQuery>,
) -> ApiResult<Vec<AuditLogEntry>> {
    let logs = state
        .audit_app()
        .list(
            query.limit.unwrap_or(100),
            query.username.as_deref(),
            query.before_id,
        )
        .await?;
    ok_json(logs)
}
