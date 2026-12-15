use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, Query, State},
};
use std::sync::Arc;

use crate::models::{ServiceNameItem, ServiceSummary};
use crate::runtime::NodeSelector;
use crate::service::AppState;
use galax_model::ServiceConfig;

/// 服务列表查询参数（支持关键词过滤与强制绕过短时快照缓存）。
#[derive(Debug, Default, serde::Deserialize)]
pub struct ServiceListQuery {
    pub keyword: Option<String>,
    #[serde(default)]
    pub force_refresh: bool,
    pub node_id: Option<String>,
}

impl ServiceListQuery {
    fn selector(&self) -> NodeSelector {
        NodeSelector::parse(self.node_id.as_deref())
    }
}

/// 获取轻量服务名称列表（不探测实例详情）。
pub async fn get_service_names(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Vec<ServiceNameItem>> {
    let names = state
        .service_app()
        .list_names(&query.selector())
        .await
        .map_err(|error| ApiError::internal("查询服务名称列表失败", error))?;
    ok_json(names)
}

/// 获取服务列表与服务实例健康状态（默认走 2 秒短时快照缓存，支持 `keyword` 与 `force_refresh=true`）。
pub async fn get_services(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ServiceListQuery>,
) -> ApiResult<Vec<ServiceSummary>> {
    let services = state
        .service_app()
        .list(
            &query.selector(),
            query.keyword.as_deref(),
            query.force_refresh,
        )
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

/// 清理指定服务的自定义服务级配置（用于回收孤儿服务配置）。
pub async fn delete_service_config(
    State(state): State<Arc<AppState>>,
    AxumPath(service_name): AxumPath<String>,
) -> ApiResult<()> {
    state.service_app().delete_config(&service_name).await?;
    ok_json(())
}
