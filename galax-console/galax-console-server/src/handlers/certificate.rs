use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::CertificatePayload;
use crate::service::AppState;

/// 获取 TLS 证书列表，私钥不回显。
pub async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    state
        .certificate_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取 TLS 证书配置失败", e))
        .and_then(ok_json)
}

/// 创建或更新 TLS 证书。
pub async fn create_tls_certificate(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CertificatePayload>,
) -> ApiResult<()> {
    state
        .certificate_app()
        .save(payload.name, payload.cert, payload.key)
        .await?;
    ok_json(())
}

/// 删除 TLS 证书，仍被域名引用时拒绝。
pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<()> {
    state.certificate_app().delete(&id).await?;
    ok_json(())
}
