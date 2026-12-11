use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::{ServiceApplication, ServiceSummary};
use crate::models::ServiceConfigPayload;
use crate::service::{ApiResponse, AppState};

/// 获取服务列表与服务实例健康状态。
pub async fn get_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = ServiceApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.list().await {
        Ok(services) => Json(ApiResponse::success(services)).into_response(),
        Err(error) => {
            log::error!("查询服务列表失败: {:?}", error);
            Json(ApiResponse::success(Vec::<ServiceSummary>::new())).into_response()
        }
    }
}

/// 更新服务级负载均衡、协议、健康检查与超时配置。
pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfigPayload>,
) -> impl IntoResponse {
    let protocol = match payload.protocol.as_deref() {
        None | Some("http") => galax_config::UpstreamProtocol::Http,
        Some("h2") => galax_config::UpstreamProtocol::Http2,
        Some("websocket") => galax_config::UpstreamProtocol::WebSocket,
        Some(other) => return bad_request(format!("未知的协议类型: {other}")),
    };
    let service = galax_config::ServiceConfig {
        lb_policy: payload.lb_policy,
        protocol,
        tls: payload.tls.unwrap_or(false),
        health_check: payload.health_check,
        timeout: payload.timeout,
    };

    let app = ServiceApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.update(&service_name, service).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}
