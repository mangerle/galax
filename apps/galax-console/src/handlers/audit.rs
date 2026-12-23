use axum::extract::{Query, State};
use serde::Deserialize;
use std::sync::Arc;

use super::common::*;
use crate::application::{AuditLogEntry, AuditLogFilter, AuditStatusFilter};
use crate::server::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct AuditLogQuery {
    pub limit: Option<u32>,
    pub username: Option<String>,
    /// 操作类型或分类前缀（如 `config_change`、`login_failed`）。
    pub action: Option<String>,
    /// HTTP 写操作方法（`POST` / `PUT` / `DELETE` / `PATCH`）。
    pub method: Option<String>,
    /// 执行结果筛选：`success`（状态码 `< 400`）或 `failed`（状态码 `>= 400`）。
    pub status: Option<String>,
    /// 创建时间下界（Unix 秒，含边界）。
    pub start_at: Option<i64>,
    /// 创建时间上界（Unix 秒，含边界）。
    pub end_at: Option<i64>,
    /// 游标分页上界：仅返回 id 小于该值的更早日志记录。
    pub before_id: Option<i64>,
}

/// 解析 `status` 查询参数。
fn parse_status_filter(raw: Option<&str>) -> Result<Option<AuditStatusFilter>, ApiError> {
    let Some(trimmed) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match trimmed.to_ascii_lowercase().as_str() {
        "success" => Ok(Some(AuditStatusFilter::Success)),
        "failed" => Ok(Some(AuditStatusFilter::Failed)),
        _ => Err(ApiError::bad_request("status 仅支持 success 或 failed")),
    }
}

/// 查询管理端审计日志（默认最近 100 条，单次最多 500 条，支持多维过滤与 id 游标向前翻页）。
pub async fn list_audit_logs_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuditLogQuery>,
) -> ApiResult<Vec<AuditLogEntry>> {
    let status = parse_status_filter(query.status.as_deref())?;
    let filter = AuditLogFilter {
        limit: query.limit.unwrap_or(100),
        username: query.username,
        action: query.action,
        method: query.method,
        status,
        start_at: query.start_at,
        end_at: query.end_at,
        before_id: query.before_id,
    };
    let logs = state.audit_app().list(filter).await?;
    ok_json(logs)
}
