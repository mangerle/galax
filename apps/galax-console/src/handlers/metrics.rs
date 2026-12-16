use axum::extract::{Query, State};
use std::sync::Arc;

use super::common::*;
use crate::service::AppState;
use galax_common::SystemMetrics;

/// 运行监控指标接口（节点运行态通过 HTTP 客户端查询并做短时缓存）。
pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Arc<SystemMetrics>> {
    let collected = state
        .runtime_client()
        .metrics(&query.selector())
        .await
        .map_err(|error| ApiError::internal("采集运行监控指标失败", error))?;
    ok_json(Arc::new(collected))
}
