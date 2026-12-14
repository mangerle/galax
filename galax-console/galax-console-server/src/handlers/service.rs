use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use std::sync::Arc;

use crate::application::{ServiceNameItem, ServiceSummary};
use crate::service::AppState;
use galax_model::ServiceConfig;

/// 获取轻量服务名称列表（不探测实例详情）。
pub async fn get_service_names(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<ServiceNameItem>> {
    let names = state
        .service_app()
        .list_names()
        .await
        .map_err(|error| ApiError::internal("查询服务名称列表失败", error))?;
    ok_json(names)
}

/// 获取服务列表与服务实例健康状态。
pub async fn get_services(State(state): State<Arc<AppState>>) -> ApiResult<Vec<ServiceSummary>> {
    let services = state
        .service_app()
        .list()
        .await
        .map_err(|error| ApiError::internal("查询服务列表失败", error))?;
    ok_json(services)
}

/// 更新服务级负载均衡、协议、健康检查与超时配置（直接使用 `galax_model::ServiceConfig`）。
pub async fn update_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
    Json(payload): Json<ServiceConfig>,
) -> ApiResult<()> {
    state.service_app().update(&service_name, payload).await?;
    ok_json(())
}
