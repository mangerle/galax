use axum::extract::{Query, State};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::common::*;
use crate::service::AppState;
use galax_console_contracts::SystemMetrics;

/// 监控指标短时快照 TTL：吸收多标签页或并发轮询导致的重复采集开销。
const METRICS_CACHE_TTL: Duration = Duration::from_secs(1);

pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Arc<SystemMetrics>> {
    {
        let cache = state.metrics_cache.lock();
        if let Some((captured_at, snapshot)) = cache.as_ref()
            && captured_at.elapsed() < METRICS_CACHE_TTL
        {
            return ok_json(Arc::clone(snapshot));
        }
    }

    let collected = state
        .runtime_view()
        .metrics(&query.selector())
        .await
        .map_err(|error| ApiError::internal("采集运行监控指标失败", error))?;
    let snapshot = Arc::new(collected);
    {
        let mut cache = state.metrics_cache.lock();
        *cache = Some((Instant::now(), Arc::clone(&snapshot)));
    }
    ok_json(snapshot)
}
