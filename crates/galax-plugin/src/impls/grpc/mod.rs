pub mod status;
#[cfg(test)]
mod tests;
pub mod timeout;

pub use status::GrpcStatusCode;
pub use timeout::parse_grpc_timeout;

use crate::context::{PluginCtx, RequestInfo};
use crate::headers::{GRPC_MESSAGE, GRPC_STATUS, GRPC_TIMEOUT};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::sync::Arc;

pub use galax_plugin_schema::grpc::*;

/// gRPC 响应状态扩展状态（以请求级类型化扩展存放在插件私有状态中）。
#[derive(Debug, Clone)]
pub struct GrpcStatusState {
    /// gRPC 状态码
    status: u32,
    /// gRPC 状态描述（可选）
    message: Option<String>,
}

impl GrpcStatusState {
    /// 返回 gRPC 状态码。
    #[inline]
    pub fn status(&self) -> u32 {
        self.status
    }

    /// 返回 gRPC 状态描述。
    #[inline]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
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
        ctx: &mut PluginCtx,
    ) -> Option<GrpcStatusCode> {
        if let Some(status_str) = headers.get(&GRPC_STATUS).and_then(|v| v.to_str().ok())
            && let Ok(code) = status_str.trim().parse::<u32>()
        {
            let grpc_status = GrpcStatusCode::from_u32(code);
            let message = headers
                .get(&GRPC_MESSAGE)
                .and_then(|v| v.to_str().ok())
                .map(galax_model::url_util::percent_decode);
            ctx.set_protocol_status(code, message.clone());
            ctx.set_extension(GrpcStatusState {
                status: code,
                message,
            });
            return Some(grpc_status);
        }
        None
    }
}

impl GatewayPlugin for GrpcGovernancePlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        let mut phases = PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER;
        if self.log_details {
            phases = phases | PluginPhases::LOGGING;
        }
        phases
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        if let Some(timeout_str) = session
            .req_header()
            .headers
            .get(&GRPC_TIMEOUT)
            .and_then(|v| v.to_str().ok())
            && let Some(duration) = parse_grpc_timeout(timeout_str)
            && !duration.is_zero()
        {
            ctx.set_upstream_read_timeout(duration);
            if self.log_details {
                log::debug!("GrpcGovernance: 应用 gRPC 上游超时上限: {:?}", duration);
            }
        }

        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        if let Some(grpc_status) = self.extract_grpc_status(&upstream_response.headers, ctx) {
            if self.status_mapping && grpc_status != GrpcStatusCode::Ok {
                let http_code = grpc_status.to_http_status();
                if let Ok(status) = http::StatusCode::from_u16(http_code) {
                    upstream_response.set_status(status).map_err(|error| {
                        crate::PluginError::execution(
                            self.name(),
                            "response_filter",
                            format!("设置 gRPC 映射状态码失败: {error:?}"),
                        )
                    })?;
                }
            }
            if self.log_details && grpc_status != GrpcStatusCode::Ok {
                let msg = ctx
                    .extension::<GrpcStatusState>()
                    .and_then(|s| s.message())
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

    fn logging(&self, _session: &mut Session, ctx: &mut PluginCtx) {
        if self.log_details
            && let Some(grpc) = ctx.extension::<GrpcStatusState>()
        {
            let grpc_status = GrpcStatusCode::from_u32(grpc.status());
            let msg = grpc
                .message()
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(GrpcGovernancePlugin::new(config).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(GrpcGovernancePlugin, galax_plugin_schema::grpc::META);
