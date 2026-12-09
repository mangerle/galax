use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::service::{ApiResponse, AppState};
use galax_common::DiscoveryConfig;

/// 控制台返回给前端的发现源敏感凭据脱敏哨兵字符串。
const SECRET_MASK: &str = "******";

/// 序列化为面向控制台/外部展示的 JSON，对所有含密码的发现源变体（Nacos / Eureka）
/// 统一将非空 `password` 脱敏为 [`SECRET_MASK`]。
fn to_redacted_json(src: &DiscoveryConfig) -> serde_json::Value {
    let mut cfg_json = serde_json::to_value(src).unwrap_or(serde_json::json!(null));
    let has_password = match src {
        DiscoveryConfig::Nacos { password, .. } | DiscoveryConfig::Eureka { password, .. } => {
            password.is_some()
        }
        DiscoveryConfig::Static { .. } | DiscoveryConfig::Dns { .. } => false,
    };
    if has_password && let Some(obj) = cfg_json.as_object_mut() {
        obj.insert("password".to_string(), serde_json::json!(SECRET_MASK));
    }
    cfg_json
}

/// 还原控制台更新请求中以 [`SECRET_MASK`] 哨兵占位提交的密码字段，保留 `original` 中的真实密码。
fn restore_redacted_secrets(new_src: &mut DiscoveryConfig, original: &DiscoveryConfig) {
    match (new_src, original) {
        (
            DiscoveryConfig::Nacos {
                password: new_pw, ..
            },
            DiscoveryConfig::Nacos {
                password: old_pw, ..
            },
        )
        | (
            DiscoveryConfig::Eureka {
                password: new_pw, ..
            },
            DiscoveryConfig::Eureka {
                password: old_pw, ..
            },
        ) => {
            if new_pw
                .as_ref()
                .is_some_and(|password| password.expose_secret() == SECRET_MASK)
            {
                *new_pw = old_pw.clone();
            }
        }
        (DiscoveryConfig::Static { .. }, _)
        | (DiscoveryConfig::Dns { .. }, _)
        | (DiscoveryConfig::Nacos { .. }, _)
        | (DiscoveryConfig::Eureka { .. }, _) => {}
    }
}

/// 获取服务发现源列表,附带运行期是否已在 Composite 生效的状态。
pub async fn list_discovery_sources(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);
    let active_ids: std::collections::HashSet<String> = state
        .gateway
        .control
        .discovery
        .client_ids()
        .into_iter()
        .collect();

    let items: Vec<serde_json::Value> = config
        .discovery_sources
        .iter()
        .map(|src| {
            let cfg_json = to_redacted_json(src);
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
            // 密码哨兵:识别并保留原密码(Nacos / Eureka),防止真实口令被覆盖为 ******。
            restore_redacted_secrets(&mut payload, &config.discovery_sources[idx]);
            config.discovery_sources[idx] = payload;
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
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
            log::info!("成功删除发现源 [id={}]", source_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_redacts_and_restores_nacos_and_eureka_passwords() {
        let eureka = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 5,
            username: Some("admin".to_string()),
            password: Some("eureka-secret".into()),
        };
        let redacted = to_redacted_json(&eureka);
        assert_eq!(redacted["password"], SECRET_MASK);

        let mut updated_with_mask = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 10,
            username: Some("admin".to_string()),
            password: Some(SECRET_MASK.into()),
        };
        restore_redacted_secrets(&mut updated_with_mask, &eureka);
        match &updated_with_mask {
            DiscoveryConfig::Eureka { password, .. } => {
                assert_eq!(
                    password.as_ref().map(|value| value.expose_secret()),
                    Some("eureka-secret")
                );
            }
            _ => unreachable!(),
        }

        let mut updated_with_new_pw = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("new-secret".into()),
        };
        let orig_nacos = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("old-secret".into()),
        };
        assert_eq!(to_redacted_json(&orig_nacos)["password"], SECRET_MASK);
        restore_redacted_secrets(&mut updated_with_new_pw, &orig_nacos);
        match &updated_with_new_pw {
            DiscoveryConfig::Nacos { password, .. } => {
                assert_eq!(
                    password.as_ref().map(|value| value.expose_secret()),
                    Some("new-secret")
                );
            }
            _ => unreachable!(),
        }
    }
}
