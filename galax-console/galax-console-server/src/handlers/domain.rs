use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::DomainPayload;
use crate::service::AppState;

/// 获取域名与 HTTPS 模式配置。
pub async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    state
        .domain_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取域名配置失败", e))
        .and_then(ok_json)
}

/// 创建或更新域名配置。
pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainPayload>,
) -> ApiResult<()> {
    let https_mode = match payload.protocol.as_str() {
        "http" => galax_model::HttpsMode::Off,
        "https" if payload.must_https => galax_model::HttpsMode::Force,
        "https" => galax_model::HttpsMode::On,
        other => {
            return Err(ApiError::bad_request(format!(
                "未知的 protocol 值 [{}],仅支持 http/https",
                other
            )));
        }
    };
    let domain = galax_model::DomainConfig {
        host: payload.name,
        certificate_id: payload.cert_identifier.filter(|value| !value.is_empty()),
        https_mode,
    };
    state.domain_app().save(domain).await?;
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
