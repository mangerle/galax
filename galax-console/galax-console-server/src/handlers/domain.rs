use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use std::sync::Arc;

use crate::service::AppState;
use galax_model::DomainConfig;

/// 获取域名与 HTTPS 模式配置（直接复用 `galax_model::DomainConfig`）。
pub async fn get_domains(State(state): State<Arc<AppState>>) -> ApiResult<Vec<DomainConfig>> {
    let domains = state
        .domain_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取域名配置失败", e))?;
    ok_json(domains)
}

/// 创建或更新域名配置。
pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainConfig>,
) -> ApiResult<()> {
    state.domain_app().save(payload).await?;
    ok_json(())
}

/// 删除域名配置。
pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> ApiResult<()> {
    state.domain_app().delete(&name).await?;
    ok_json(())
}
