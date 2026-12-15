use axum::extract::{Query, State};
use serde::Deserialize;
use std::sync::Arc;

use super::common::*;
use crate::admin::AuditLogEntry;
use crate::service::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct AuditLogQuery {
    pub limit: Option<u32>,
    pub username: Option<String>,
}

/// 查询管理端审计日志（默认最近 100 条，单次最多 500 条）。
pub async fn list_audit_logs_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuditLogQuery>,
) -> ApiResult<Vec<AuditLogEntry>> {
    let logs = state
        .audit_store
        .list_audit_logs(query.limit.unwrap_or(100), query.username.as_deref())
        .await
        .map_err(|error| ApiError::internal("读取审计日志失败", error))?;
    ok_json(logs)
}
