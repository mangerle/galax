use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::DomainPayload;
use crate::service::{ApiResponse, AppState};

pub async fn get_domains(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    let list: Vec<serde_json::Value> = config
        .domains
        .iter()
        .map(|d| {
            serde_json::json!({
                "name": d.host,
                "httpsMode": d.https_mode,
                "certIdentifier": d.certificate_id,
                // DomainConfig 暂无创建时间字段,返回空串由前端处理展示
                "createTime": ""
            })
        })
        .collect();

    Json(ApiResponse::success(list)).into_response()
}

pub async fn create_domain(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DomainPayload>,
) -> impl IntoResponse {
    // 未知协议串显式拒绝,不再静默降级为 HTTP(与 update_service_config 的修复
    // 一致):"HTTPS"/"Http "/笔误等都会让域名意外失去 TLS 强制,且保存时不报错、
    // 线上 HTTPS 悄然变明文。仅接受 http/https 两个精确值。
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
        host: payload.name.clone(),
        certificate_id: payload.cert_identifier.filter(|s| !s.is_empty()),
        https_mode,
    };

    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if let Some(pos) = config.domains.iter().position(|d| d.host == domain.host) {
                config.domains[pos] = domain;
            } else {
                config.domains.push(domain);
            }
            Ok(())
        }))
        .await;

    match result {
        Ok(_) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功保存域名配置 [name={}] 到配置", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn delete_domain(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    let name_for_modify = name.clone();
    match state
        .config_store
        .modify_all(Box::new(move |config| {
            config.domains.retain(|d| d.host != name_for_modify);
            Ok(())
        }))
        .await
    {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除域名 [name={}]", name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
