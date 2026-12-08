pub mod frame;
pub mod status;
#[cfg(test)]
mod tests;
pub mod timeout;

pub use frame::GrpcFrame;
pub use status::GrpcStatusCode;
pub use timeout::{format_grpc_timeout, parse_grpc_timeout};

use crate::context::{GatewayCtx, GrpcStatusState};
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

/// gRPC 流量治理插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct GrpcGovernanceConfig {
    /// 是否在网关侧将 gRPC 业务错误码转换为对应的 HTTP 错误状态码（默认 false，即保持原生 gRPC 透传）
    #[serde(default)]
    pub status_mapping: bool,

    /// 是否在访问日志与调试日志中详细记录 gRPC 状态码与业务错误详情（默认 true）
    #[serde(default = "crate::impls::default_true")]
    pub log_details: bool,
}

/// gRPC 治理与状态感知插件（GrpcGovernance）
pub struct GrpcGovernancePlugin {
    pub status_mapping: bool,
    pub log_details: bool,
}

impl GrpcGovernancePlugin {
    pub fn new(config: GrpcGovernanceConfig) -> anyhow::Result<Self> {
        Ok(Self {
            status_mapping: config.status_mapping,
            log_details: config.log_details,
        })
    }

    /// 从 Headers 或 Trailers 中提取 grpc-status 和 grpc-message
    fn extract_grpc_status(
        &self,
        headers: &http::HeaderMap,
        ctx: &mut GatewayCtx,
    ) -> Option<GrpcStatusCode> {
        if let Some(status_str) = headers.get("grpc-status").and_then(|v| v.to_str().ok())
            && let Ok(code) = status_str.trim().parse::<u32>()
        {
            let grpc_status = GrpcStatusCode::from_u32(code);
            let message = headers
                .get("grpc-message")
                .and_then(|v| v.to_str().ok())
                .map(galax_common::url_util::percent_decode);
            ctx.set_state(GrpcStatusState {
                status: code,
                message,
            });
            return Some(grpc_status);
        }
        None
    }
}

#[async_trait]
impl GatewayPlugin for GrpcGovernancePlugin {
    fn name(&self) -> &str {
        "GrpcGovernance"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
            | PluginPhases::RESPONSE_FILTER
            | PluginPhases::RESPONSE_BODY_FILTER
            | PluginPhases::LOGGING
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();

        // 检查是否包含 grpc-timeout
        if let Some(timeout_str) = req_header
            .headers
            .get("grpc-timeout")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(duration) = parse_grpc_timeout(timeout_str) {
                log::debug!("GrpcGovernance: 检测到 gRPC 超时设置: {:?}", duration);
            }
        }

        Ok(PluginAction::Continue)
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        // 尝试从 Response Header 中提取 (Trailers-Only 场景或常规 gRPC 响应头)
        if let Some(grpc_status) = self.extract_grpc_status(&upstream_response.headers, ctx) {
            if self.status_mapping && grpc_status != GrpcStatusCode::Ok {
                let http_code = grpc_status.to_http_status();
                if let Ok(status) = http::StatusCode::from_u16(http_code) {
                    upstream_response.set_status(status)?;
                }
            }
            if self.log_details && grpc_status != GrpcStatusCode::Ok {
                let msg = ctx
                    .get_state::<GrpcStatusState>()
                    .and_then(|s| s.message.as_deref())
                    .unwrap_or_else(|| grpc_status.description_zh());
                log::warn!(
                    "GrpcGovernance: 上游 gRPC 响应业务错误 [{} ({}): {}]",
                    grpc_status.as_str(),
                    grpc_status as u32,
                    msg
                );
            }
        }

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<bytes::Bytes>,
        _end_of_stream: bool,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        Ok(PluginAction::Continue)
    }

    async fn logging(&self, _session: &mut Session, ctx: &mut GatewayCtx) {
        if self.log_details
            && let Some(grpc) = ctx.get_state::<GrpcStatusState>()
        {
            let grpc_status = GrpcStatusCode::from_u32(grpc.status);
            let msg = grpc
                .message
                .as_deref()
                .unwrap_or_else(|| grpc_status.description_zh());
            log::debug!(
                "GrpcGovernance: 请求 [{}] gRPC 状态: {} ({} - \"{}\")",
                ctx.request_id_str(),
                grpc_status.as_str(),
                grpc.status,
                msg
            );
        }
    }
}

impl GatewayPluginWithConfig for GrpcGovernancePlugin {
    type Config = GrpcGovernanceConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(GrpcGovernancePlugin::new(config)?))
    }
}

crate::register_plugin!(GrpcGovernancePlugin, "GrpcGovernance");
