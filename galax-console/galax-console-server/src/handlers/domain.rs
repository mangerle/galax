use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::DomainApplication;
use crate::models::DomainPayload;
use crate::service::{ApiResponse, AppState};

/// 获取域名与 HTTPS 模式配置。
pub async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = DomainApplication::new(state.config_store.clone());
    match app.list().await {
        Ok(list) => Json(ApiResponse::success(list)).into_response(),
        Err(error) => {
            log::error!("读取域名配置失败: {:?}", error);
            internal_server_error("读取域名配置失败")
        }
    }
}

/// 创建或更新域名配置。
pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainPayload>,
) -> impl IntoResponse {
    match payload.protocol.as_str() {
        "http" | "https" => {}
        other => {
            return bad_request(format!("未知的 protocol 值 [{}],仅支持 http/https", other));
        }
    }
    let https_mode = if payload.protocol == "https" {
        if payload.must_https {
            galax_config::HttpsMode::Force
        } else {
            galax_config::HttpsMode::On
        }
    } else {
        galax_config::HttpsMode::Off
    };
    let domain = galax_config::DomainConfig {
        host: payload.name,
        certificate_id: payload.cert_identifier.filter(|value| !value.is_empty()),
        https_mode,
    };
    let app = DomainApplication::new(state.config_store.clone());
    match app.save(domain).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 删除域名配置。
pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    let app = DomainApplication::new(state.config_store.clone());
    match app.delete(&name).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}
