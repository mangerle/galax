use super::common::*;
use axum::extract::{Path as AxumPath, State};
use std::sync::Arc;

use crate::application::{
    AcmeIssueRequest, AcmeIssueResult, CertificateRenewalStatus, CertificateSummary,
};
use crate::server::AppState;
use galax_model::CertificateConfig;

/// 获取轻量 TLS 证书 ID 列表（不含 PEM 与私钥，所有已认证用户可读，供域名绑定下拉使用）。
pub async fn get_tls_certificate_names(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<String>> {
    let names = state
        .certificate_app()
        .list_names()
        .await
        .map_err(|e| ApiError::internal("读取 TLS 证书名称列表失败", e))?;
    ok_json(names)
}

/// 获取 TLS 证书列表，私钥不回显（仅管理员）。
pub async fn get_tls_certificates(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<CertificateSummary>> {
    let certs = state
        .certificate_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取 TLS 证书配置失败", e))?;
    ok_json(certs)
}

/// 严格新建 TLS 证书（201 Created，重名返回 409 Conflict）。
pub async fn create_tls_certificate(
    State(state): State<Arc<AppState>>,
    ApiJson(payload): ApiJson<CertificateConfig>,
) -> ApiCreated<()> {
    state.certificate_app().create(payload).await?;
    created_json(())
}

/// 严格更新已有 TLS 证书（不存在返回 404 NotFound，私钥留空保留原值）。
pub async fn update_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    ApiJson(payload): ApiJson<CertificateConfig>,
) -> ApiResult<()> {
    if payload.id != id {
        return Err(ApiError::bad_request(format!(
            "证书 ID 不可修改:路径 [{}] 与请求体 id [{}] 不一致,改名请删除后重建",
            id, payload.id
        )));
    }
    state.certificate_app().update(&id, payload).await?;
    ok_json(())
}

/// 删除 TLS 证书，仍被域名引用时拒绝。
pub async fn delete_tls_certificate(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<()> {
    state.certificate_app().delete(&id).await?;
    ok_json(())
}

/// 查询全部 TLS 证书距到期剩余天数与 30 天续签窗口状态（仅管理员）。
pub async fn get_tls_acme_renewal_status(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<CertificateRenewalStatus>> {
    ok_json(state.certificate_app().renewal_status())
}

/// 触发独立 ACME 证书签发或续签（支持 HTTP-01 与 DNS-01 Webhook，仅管理员）。
pub async fn issue_tls_acme_certificate(
    State(state): State<Arc<AppState>>,
    ApiJson(payload): ApiJson<AcmeIssueRequest>,
) -> ApiResult<AcmeIssueResult> {
    let result = state
        .certificate_app()
        .issue_acme(&payload)
        .await
        .map_err(|e| ApiError::bad_request(format!("ACME 证书签发失败: {e}")))?;
    ok_json(result)
}
