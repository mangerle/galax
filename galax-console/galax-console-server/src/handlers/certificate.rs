use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::CertificateApplication;
use crate::models::CertificatePayload;
use crate::service::{ApiResponse, AppState};

/// 获取 TLS 证书列表，私钥不回显。
pub async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = CertificateApplication::new(state.config_store.clone());
    match app.list().await {
        Ok(list) => Json(ApiResponse::success(list)).into_response(),
        Err(error) => {
            log::error!("读取 TLS 证书配置失败: {:?}", error);
            internal_server_error("读取 TLS 证书配置失败")
        }
    }
}

/// 创建或更新 TLS 证书。
pub async fn create_tls_certificate(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CertificatePayload>,
) -> impl IntoResponse {
    let app = CertificateApplication::new(state.config_store.clone());
    match app.save(payload.name, payload.cert, payload.key).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 删除 TLS 证书，仍被域名引用时拒绝。
pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let app = CertificateApplication::new(state.config_store.clone());
    match app.delete(&id).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}
