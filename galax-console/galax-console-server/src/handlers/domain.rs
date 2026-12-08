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

    // 「证书存在性检查 + upsert」整体移入 modify_all 闭包,与全量 validate
    // 同域(写锁/事务内)执行:消除锁外「先读配置检查、后锁内写入」的 TOCTOU
    // (检查通过后、写入前证书被并发删除,仍会写入悬空引用)。
    // 校验失败包装为 ValidationErr -> 400,前端能拿到具体原因。
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if let Some(cert_id) = &domain.certificate_id {
                if !config.certificates.iter().any(|c| &c.id == cert_id) {
                    anyhow::bail!(StoreError::Validation(format!(
                        "关联证书 [{}] 不存在",
                        cert_id
                    )));
                }
            }
            // 存在就更新，不存在就插入(upsert 语义)
            if let Some(existing) = config.domains.iter_mut().find(|d| d.host == domain.host) {
                *existing = domain;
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
    match state.config_store.delete_domain(&name).await {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除域名 [name={}]", name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
