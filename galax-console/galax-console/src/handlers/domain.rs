use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use galax_model::DomainConfig;
use std::sync::Arc;

use crate::service::AppState;

/// 获取域名与 HTTPS 模式配置（直接复用 `galax_model::DomainConfig`）。
pub async fn get_domains(State(state): State<Arc<AppState>>) -> ApiResult<Vec<DomainConfig>> {
    let domains = state
        .domain_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取域名配置失败", e))?;
    ok_json(domains)
}

/// 严格新建域名配置（201 Created，重名返回 409 Conflict）。
pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainConfig>,
) -> ApiCreated<()> {
    state.domain_app().create(payload).await?;
    created_json(())
}

/// 严格更新已有域名配置（不支持改名，目标不存在返回 404 NotFound）。
pub async fn update_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    Json(payload): Json<DomainConfig>,
) -> ApiResult<()> {
    if !payload.host.eq_ignore_ascii_case(&name) {
        return Err(ApiError::bad_request(format!(
            "域名不可修改:路径 [{}] 与请求体 host [{}] 不一致,改名请删除后重建",
            name, payload.host
        )));
    }
    state.domain_app().update(&name, payload).await?;
    ok_json(())
}

/// 删除域名配置，仍被路由引用时拒绝。
pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> ApiResult<()> {
    state.domain_app().delete(&name).await?;
    ok_json(())
}
