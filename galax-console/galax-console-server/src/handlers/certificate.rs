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

            // 解析证书有效期:仅接受 PEM 文本直接解析。
            // 不再把 cert 内容当作本地文件路径读盘——那会把任意路径变成
            // 文件存在性/内容 oracle(安全风险),证书文件路径场景由网关静态配置
            // (cert_path/key_path)承载,控制台展示为空值即可。
            let mut validity_start = "".to_string();
            let mut validity_end = "".to_string();
            if let Ok(x509) = openssl::x509::X509::from_pem(c.cert.as_bytes()) {
                validity_start = x509.not_before().to_string();
                validity_end = x509.not_after().to_string();
            } else {
                // 解析失败(非 PEM 文本)返回空值,前端已兼容空值展示
                log::warn!("证书 [id={}] 有效期解析失败，返回空值", c.id);
            }

            serde_json::json!({
                "name": c.id,
                "cert": c.cert,
                // 私钥不回显给浏览器:私钥全文进 DOM 放大 XSS/截屏泄露面;
                // 前端编辑时 key 为空表示保持不变,由后端保留原值。
                "key": "",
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
    // 存在就更新，不存在就插入(upsert 语义,后端锁内原子完成)。
    // 私钥为空字符串表示「保持不变」(列表接口不回显私钥,前端编辑时 key 为空):
    // 若直接覆盖,保存一次不带 key 的表单会把真实私钥清空,证书体系失效。
    let cert_id_for_log = payload.name.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let existing_key = config
                .certificates
                .iter()
                .find(|c| c.id.as_str() == payload.name.as_str())
                .map(|c| c.key.clone());
            let key = if payload.key.trim().is_empty() {
                existing_key.unwrap_or_default()
            } else {
                payload.key.clone()
            };
            let cert = galax_config::CertificateConfig {
                id: payload.name.clone(),
                cert: payload.cert.clone(),
                key,
            };
            config
                .certificates
                .retain(|c| c.id.as_str() != payload.name.as_str());
            config.certificates.push(cert);
            Ok(())
        }))
        .await;
    match result {
        Ok(_) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功保存证书 [id={}] 到配置", cert_id_for_log);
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
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除证书 [id={}]", id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}
