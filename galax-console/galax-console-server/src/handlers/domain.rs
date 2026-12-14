use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use galax_config::StoreError;
use galax_model::{DomainConfig, validate_domain_entity};
use std::sync::Arc;

use crate::application::vec_store;
use crate::service::AppState;

/// 获取域名与 HTTPS 模式配置（直接复用 `galax_model::DomainConfig`）。
pub async fn get_domains(State(state): State<Arc<AppState>>) -> ApiResult<Vec<DomainConfig>> {
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取域名配置失败", e))?;
    ok_json(config.domains.clone())
}

/// 创建或更新域名配置。
pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(mut payload): Json<DomainConfig>,
) -> ApiResult<()> {
    payload.certificate_id = payload
        .certificate_id
        .filter(|value| !value.trim().is_empty());
    validate_domain_entity(&payload)
        .map_err(|error| StoreError::Validation(error.message().to_string()))?;
    let domain_name = payload.host.clone();
    vec_store(&state.config_store, |c| &mut c.domains, |d| &d.host)
        .upsert(payload)
        .await?;
    log::info!("成功保存域名配置 [name={}] 到配置", domain_name);
    ok_json(())
}

/// 删除域名配置。
pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> ApiResult<()> {
    vec_store(&state.config_store, |c| &mut c.domains, |d| &d.host)
        .delete_idempotent(&name)
        .await?;
    log::info!("成功删除域名 [name={}]", name);
    ok_json(())
}
