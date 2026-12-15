use axum::extract::{Query, State};
use std::sync::Arc;

use super::common::*;
use crate::service::AppState;
use galax_console_contracts::SystemMetrics;

/// 运行监控指标接口（短时快照缓存由具体 `RuntimeView` 实现负责）。
pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Arc<SystemMetrics>> {
    let collected = state
        .runtime_view()
        .metrics(&query.selector())
        .await
        .map_err(|error| ApiError::internal("采集运行监控指标失败", error))?;
    ok_json(Arc::new(collected))
}
