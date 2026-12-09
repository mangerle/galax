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
    // 全部校验与「保持不变」的旧私钥读取都移入 modify_all 闭包(后端锁内
    // 权威读取):旧实现在锁外用带缓存的 load_config_or_err! 读 existing_key,
    // 两管理员并发编辑同一证书时,后保存者以空 key 表单把已被对方更新的
    // 旧私钥写回(与旧证书配对校验可通过),落盘后证书/私钥失配,网关 TLS
    // 重建失败且配置与运行态不一致。锁内读取消除该 TOCTOU。
    let payload_name = payload.name.clone();
    let payload_cert = payload.cert.clone();
    let payload_key = payload.key.clone();
    let cert_id_for_log = payload_name.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| -> anyhow::Result<()> {
            // 1. 证书必须可解析为 X509 PEM,否则 400:坏证书落盘会导致网关 TLS 构建失败
            let x509 = openssl::x509::X509::from_pem(payload_cert.as_bytes()).map_err(|_| {
                StoreError::Validation("证书内容不是合法的 PEM 格式,无法解析".to_string())
            })?;
            // 2. 确定最终私钥:表单 key 为空表示「保持不变」(列表接口不回显私钥,
            //    前端编辑时 key 为空);新建证书时无旧私钥可沿用 -> 400 明确提示
            let key = if payload_key.trim().is_empty() {
                config
                    .certificates
                    .iter()
                    .find(|c| c.id == payload_name)
                    .map(|c| c.key.clone())
                    .filter(|k| !k.trim().is_empty())
                    .ok_or_else(|| {
                        StoreError::Validation(
                            "私钥不能为空:新建证书必须提供与证书配对的私钥".to_string(),
                        )
                    })?
            } else {
                payload_key.clone()
            };
            // 3. 私钥必须可解析为 PEM,且与证书公钥配对:统一比较 SubjectPublicKeyInfo
            //    DER,兼容 RSA/EC 等任意算法,杜绝「证书与私钥不是同一对」的静默错配
            let pkey = openssl::pkey::PKey::private_key_from_pem(key.as_bytes()).map_err(|_| {
                StoreError::Validation("私钥不是合法的 PEM 格式,无法解析".to_string())
            })?;
            let cert_public_der = x509
                .public_key()
                .and_then(|p| p.public_key_to_der())
                .map_err(|_| StoreError::Validation("无法读取证书公钥".to_string()))?;
            let key_public_der = pkey
                .public_key_to_der()
                .map_err(|_| StoreError::Validation("无法从私钥派生公钥".to_string()))?;
            if cert_public_der != key_public_der {
                return Err(StoreError::Validation(
                    "证书与私钥不匹配:请确保证书与私钥来自同一对密钥".to_string(),
                )
                .into());
            }
            // 4. 存在就更新，不存在就插入(upsert 语义,后端锁内原子完成)。
            //    私钥为空字符串表示「保持不变」(列表接口不回显私钥,前端编辑时 key 为空):
            //    若直接覆盖,保存一次不带 key 的表单会把真实私钥清空,证书体系失效。
            let cert = galax_config::CertificateConfig {
                id: payload_name,
                cert: payload_cert,
                key,
            };
            config
                .certificates
                .retain(|c| c.id.as_str() != cert.id.as_str());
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
    let id_for_log = id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if let Some(d) = config
                .domains
                .iter()
                .find(|d| d.certificate_id.as_deref() == Some(id.as_str()))
            {
                anyhow::bail!(StoreError::Conflict(format!(
                    "证书 [{}] 正在被域名 [{}] 引用，请先解绑后再删除",
                    id, d.host
                )));
            }
            let before = config.certificates.len();
            config.certificates.retain(|c| c.id != id);
            if config.certificates.len() == before {
                anyhow::bail!(StoreError::NotFound(format!("未找到要删除的证书: {}", id)));
            }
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
