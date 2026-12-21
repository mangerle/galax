//! HTTP/JSON ↔ gRPC 自动转码管理 API（CRUD + `.pb` 解析预览 + Reflection 反射同步）。

use std::sync::Arc;

use axum::extract::{Extension, Path as AxumPath, State};
use galax_grpc_transcode::DescriptorInspection;
use galax_model::{GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource};
use serde::Deserialize;

use super::common::*;
use crate::application::GrpcReflectResult;
use crate::models::UserRole;
use crate::server::AppState;

/// 本地文件描述符源等价于读取服务器磁盘文件，仅允许管理员使用。
fn ensure_descriptor_source_allowed(
    current: &CurrentUser,
    source: &ProtoDescriptorSource,
) -> Result<(), ApiError> {
    if current.role != UserRole::Admin && matches!(source, ProtoDescriptorSource::File { .. }) {
        return Err(ApiError::forbidden(
            "本地磁盘 .pb 文件路径仅管理员可配置，请改用上传 .pb（inline_base64）或 Reflection 同步",
        ));
    }
    Ok(())
}

/// 列出全部 gRPC 转码服务配置。
pub async fn get_grpc_transcode_services(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<GrpcTranscodeServiceConfig>> {
    let items = state
        .grpc_transcode_app()
        .list()
        .await
        .map_err(|err| ApiError::internal("读取 gRPC 转码服务配置失败", err))?;
    ok_json(items)
}

/// 新建 gRPC 转码服务配置（201 Created）。
pub async fn create_grpc_transcode_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    ApiJson(payload): ApiJson<GrpcTranscodeServiceConfig>,
) -> ApiCreated<()> {
    ensure_descriptor_source_allowed(&current, &payload.descriptor)?;
    state.grpc_transcode_app().create(payload).await?;
    created_json(())
}

/// 更新已有 gRPC 转码服务配置。
pub async fn update_grpc_transcode_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    ApiJson(payload): ApiJson<GrpcTranscodeServiceConfig>,
) -> ApiResult<()> {
    ensure_descriptor_source_allowed(&current, &payload.descriptor)?;
    state.grpc_transcode_app().update(&id, payload).await?;
    ok_json(())
}

/// 删除 gRPC 转码服务配置。
pub async fn delete_grpc_transcode_service(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<()> {
    state.grpc_transcode_app().delete(&id).await?;
    ok_json(())
}

/// 描述符解析预览请求体。
#[derive(Debug, Deserialize)]
pub struct InspectGrpcDescriptorRequest {
    pub descriptor: ProtoDescriptorSource,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub custom_bindings: Vec<GrpcHttpBindingOverride>,
}

/// 解析 `.pb` 描述符并实时返回服务与 RPC 方法、流式类型及 HTTP 绑定预览。
pub async fn inspect_grpc_transcode_descriptor(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    ApiJson(payload): ApiJson<InspectGrpcDescriptorRequest>,
) -> ApiResult<DescriptorInspection> {
    ensure_descriptor_source_allowed(&current, &payload.descriptor)?;
    let result = state
        .grpc_transcode_app()
        .inspect(
            &payload.descriptor,
            &payload.services,
            &payload.custom_bindings,
        )
        .await
        .map_err(|err| ApiError::bad_request(err.to_string()))?;
    ok_json(result)
}

/// 上游 gRPC Reflection 同步请求体。
#[derive(Debug, Deserialize)]
pub struct ReflectGrpcUpstreamRequest {
    pub upstream: String,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub custom_bindings: Vec<GrpcHttpBindingOverride>,
}

/// 通过 gRPC Server Reflection 从上游拉取最新描述符并返回 `inline_base64` 与方法预览。
pub async fn reflect_grpc_transcode_upstream(
    State(state): State<Arc<AppState>>,
    ApiJson(payload): ApiJson<ReflectGrpcUpstreamRequest>,
) -> ApiResult<GrpcReflectResult> {
    let result = state
        .grpc_transcode_app()
        .reflect_upstream(
            &payload.upstream,
            &payload.services,
            &payload.custom_bindings,
        )
        .await
        .map_err(|err| ApiError::bad_request(err.to_string()))?;
    ok_json(result)
}
