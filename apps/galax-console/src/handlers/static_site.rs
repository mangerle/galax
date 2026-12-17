use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
};
use galax_model::StaticSiteConfig;
use std::sync::Arc;

use crate::server::AppState;

/// 获取静态站点配置列表（仅 admin 可访问，包含宿主机 root 路径）。
pub async fn get_static_sites(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<StaticSiteConfig>> {
    let sites = state
        .static_site_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取静态站点配置失败", e))?;
    ok_json(sites)
}

/// 获取静态站点 ID 列表，供路由编辑表单选择 `static://<site-id>` 目标。
pub async fn get_static_site_names(State(state): State<Arc<AppState>>) -> ApiResult<Vec<String>> {
    let names = state
        .static_site_app()
        .list_names()
        .await
        .map_err(|e| ApiError::internal("读取静态站点名称列表失败", e))?;
    ok_json(names)
}

/// 严格新建静态站点配置（201 Created，重复 ID 返回 409 Conflict）。
pub async fn create_static_site(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<StaticSiteConfig>,
) -> ApiCreated<()> {
    state.static_site_app().create(payload).await?;
    created_json(())
}

/// 严格更新静态站点配置（不支持改名，目标不存在返回 404 NotFound）。
pub async fn update_static_site(
    State(state): State<Arc<AppState>>,
    AxumPath(site_id): AxumPath<String>,
    Json(payload): Json<StaticSiteConfig>,
) -> ApiResult<()> {
    if payload.id != site_id {
        return Err(ApiError::bad_request(format!(
            "静态站点 ID 不可修改:路径 [{}] 与请求体 id [{}] 不一致,改名请删除后重建",
            site_id, payload.id
        )));
    }
    state.static_site_app().update(&site_id, payload).await?;
    ok_json(())
}

/// 删除静态站点配置，仍被路由引用时拒绝。
pub async fn delete_static_site(
    State(state): State<Arc<AppState>>,
    AxumPath(site_id): AxumPath<String>,
) -> ApiResult<()> {
    state.static_site_app().delete(&site_id).await?;
    ok_json(())
}
