use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::service::{ApiResponse, AppState};

/// 获取服务发现源列表,附带运行期是否已在 Composite 生效的状态。
pub async fn list_discovery_sources(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);
    let active_ids: std::collections::HashSet<String> = state
        .lb_registry
        .discovery_client()
        .map(|c| c.client_ids().into_iter().collect())
        .unwrap_or_default();

    let items: Vec<serde_json::Value> = config
        .discovery_sources
        .iter()
        .map(|src| {
            // 委托领域模型按穷尽 match 脱敏所有含密发现源（Nacos / Eureka），避免 handler 遗漏。
            let cfg_json = src.to_redacted_json();
            serde_json::json!({
                "id": src.id(),
                "type": src.type_name(),
                "enabled": src.is_enabled(),
                "active": active_ids.contains(src.id()),
                "config": cfg_json,
            })
        })
        .collect();
    (StatusCode::OK, Json(ApiResponse::success(items))).into_response()
}

/// 快速切换服务发现源的启用/停用状态。
#[derive(serde::Deserialize)]
pub struct ToggleSourcePayload {
    pub enabled: bool,
}

pub async fn toggle_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(payload): Json<ToggleSourcePayload>,
) -> impl IntoResponse {
    let source_id_for_log = source_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let src = match config
                .discovery_sources
                .iter_mut()
                .find(|s| s.id() == source_id.as_str())
            {
                Some(s) => s,
                None => {
                    anyhow::bail!(StoreError::NotFound(format!(
                        "未找到要修改的发现源: {}",
                        source_id
                    )));
                }
            };
            src.set_enabled(payload.enabled);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            state.invalidate_config_cache();
            log::info!(
                "成功{}发现源 [id={}]",
                if payload.enabled { "启用" } else { "停用" },
                source_id_for_log
            );
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn create_discovery_source(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<galax_common::DiscoveryConfig>,
) -> impl IntoResponse {
    let id = payload.id().to_string();
    // 语义校验预检(与 mcp/domain handler 对齐):Nacos 空 server_addr、
    // Static 空实例表等配置错误在写入前即回 400 携带具体原因,
    // 而非落入 modify_all 全量 validate 的笼统 500。
    if let Err(e) = galax_common::validate_discovery_source_entity(&payload) {
        return bad_request(e.to_string());
    }
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config
                .discovery_sources
                .iter()
                .any(|s| s.id() == payload.id())
            {
                anyhow::bail!(StoreError::Conflict(format!(
                    "发现源 ID [{}] 已存在",
                    payload.id()
                )));
            }
            config.discovery_sources.push(payload);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功添加发现源 [id={}]", id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 更新服务发现源(允许通过 payload.id 改名,改名时检查新 id 不冲突)。
pub async fn update_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
    Json(mut payload): Json<galax_common::DiscoveryConfig>,
) -> impl IntoResponse {
    let source_id_for_log = source_id.clone();
    // 语义校验预检(同 create):配置错误回 400 而非 500
    if let Err(e) = galax_common::validate_discovery_source_entity(&payload) {
        return bad_request(e.to_string());
    }
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let idx = match config
                .discovery_sources
                .iter()
                .position(|s| s.id() == source_id.as_str())
            {
                Some(i) => i,
                None => {
                    anyhow::bail!(StoreError::NotFound(format!(
                        "未找到要修改的发现源: {}",
                        source_id
                    )));
                }
            };
            if payload.id() != source_id.as_str()
                && config
                    .discovery_sources
                    .iter()
                    .any(|s| s.id() == payload.id())
            {
                anyhow::bail!(StoreError::Conflict(format!(
                    "发现源 ID [{}] 已存在",
                    payload.id()
                )));
            }
            // 密码哨兵:委托领域模型识别并保留原密码(Nacos / Eureka),防止真实口令被覆盖为 ******。
            payload.restore_redacted_secrets(&config.discovery_sources[idx]);
            config.discovery_sources[idx] = payload;
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功更新发现源 [id={}]", source_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 删除服务发现源。
pub async fn delete_discovery_source(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
) -> impl IntoResponse {
    let source_id_for_log = source_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.discovery_sources.len();
            config
                .discovery_sources
                .retain(|s| s.id() != source_id.as_str());
            if config.discovery_sources.len() == before {
                anyhow::bail!(StoreError::NotFound(format!(
                    "未找到要删除的发现源: {}",
                    source_id
                )));
            }
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除发现源 [id={}]", source_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
