use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::CertificatePayload;
use crate::service::{ApiResponse, AppState};

pub async fn get_tls_certificates(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    let list: Vec<serde_json::Value> = config
        .certificates
        .iter()
        .map(|c| {
            // 计算绑定当前证书的域名列表
            let domains: Vec<String> = config
                .domains
                .iter()
                .filter(|d| d.certificate_id.as_ref() == Some(&c.id))
                .map(|d| d.host.clone())
                .collect();

            // 解析证书有效期
            let mut validity_start = "".to_string();
            let mut validity_end = "".to_string();
            // 兼容性优化：网关配置的证书(c.cert)可能是 PEM 格式的证书文本，也可能是本地证书文件的物理路径。
            // 首先尝试直接作为 PEM 字节解析；若失败（可能配置的是文件路径），则尝试从物理磁盘读取文件内容后再进行解析，
            // 从而自愈由于路径配置导致控制台无法解析有效期的问题。
            let mut x509_opt = openssl::x509::X509::from_pem(c.cert.as_bytes()).ok();
            if x509_opt.is_none() {
                if let Ok(content) = std::fs::read_to_string(c.cert.trim()) {
                    x509_opt = openssl::x509::X509::from_pem(content.as_bytes()).ok();
                }
            }
            if let Some(x509) = x509_opt {
                validity_start = x509.not_before().to_string();
                validity_end = x509.not_after().to_string();
            } else {
                // 解析失败(非 PEM 文本且非可读文件路径)返回空值,前端已兼容空值展示
                log::warn!("证书 [id={}] 有效期解析失败，返回空值", c.id);
            }

            serde_json::json!({
                "name": c.id,
                "cert": c.cert,
                "key": c.key,
                "domains": domains,
                "validityStart": validity_start,
                "validityEnd": validity_end
            })
        })
        .collect();

    Json(ApiResponse::success(list)).into_response()
}

pub async fn create_tls_certificate(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CertificatePayload>,
) -> impl IntoResponse {
    let cert = galax_config::CertificateConfig {
        id: payload.name.clone(),
        cert: payload.cert.clone(),
        key: payload.key.clone(),
    };

    // 存在就更新，不存在就插入(upsert 语义,后端锁内原子完成)
    match state.config_store.upsert_certificate(cert).await {
        Ok(_) => {
            log::info!("成功保存证书 [id={}] 到配置仓库", payload.name);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    // 强引用完整性:「检查域名引用 + 删除」在 modify_all 闭包内原子完成,
    // 若还有域名绑定到该证书,拒绝删除以避免网关崩溃
    let id_for_log = id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config
                .domains
                .iter()
                .any(|d| d.certificate_id.as_ref() == Some(&id))
            {
                anyhow::bail!(ConflictErr(
                    "无法删除此证书：当前仍有域名与其绑定，请先修改域名的证书关联".to_string()
                ));
            }
            config.certificates.retain(|c| c.id != id);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            log::info!("成功删除证书 [id={}]", id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
