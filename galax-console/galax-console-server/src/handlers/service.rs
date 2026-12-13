use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use std::sync::Arc;

use crate::application::ServiceSummary;
use crate::models::ServiceConfigPayload;
use crate::service::{ApiResponse, AppState};

/// 获取服务列表与服务实例健康状态。
pub async fn get_services(
    State(state): State<Arc<AppState>>,
) -> Json<ApiResponse<Vec<ServiceSummary>>> {
    let services = match state.service_app().list().await {
        Ok(services) => services,
        Err(error) => {
            log::error!("查询服务列表失败: {:?}", error);
            Vec::new()
        }
    };
    Json(ApiResponse::success(services))
}

/// 更新服务级负载均衡、协议、健康检查与超时配置。
pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfigPayload>,
) -> ApiResult<()> {
    let protocol = match payload.protocol.as_deref() {
        None | Some("http") => galax_model::UpstreamProtocol::Http,
        Some("h2") => galax_model::UpstreamProtocol::Http2,
        Some("websocket") => galax_model::UpstreamProtocol::WebSocket,
        Some(other) => return Err(ApiError::bad_request(format!("未知的协议类型: {other}"))),
    };
    let service = galax_model::ServiceConfig {
        lb_policy: payload.lb_policy,
        protocol,
        tls: payload.tls.unwrap_or(false),
        health_check: payload.health_check,
        timeout: payload.timeout,
    };
    state.service_app().update(&service_name, service).await?;
    ok_json(())
}
