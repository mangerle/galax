use http::HeaderValue;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use std::str::FromStr;

/// 支持的请求 ID 生成算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IdAlgorithm {
    /// 标准 UUID v4（格式如：550e8400-e29b-41d4-a716-446655440000）
    #[default]
    Uuid,
    /// UUID v4 无横杠短格式（格式如：550e8400e29b41d4a716446655440000）
    ShortUuid,
}

impl IdAlgorithm {
    pub fn generate(&self) -> String {
        match self {
            IdAlgorithm::Uuid => Uuid::new_v4().to_string(),
            IdAlgorithm::ShortUuid => Uuid::new_v4().simple().to_string(),
        }
    }
}

/// 请求 ID 插件（可观测性 - 链路追踪基础设施）
///
/// 工作原理：
/// 1. 在 `request_filter` 阶段，检查请求头中是否已存在请求 ID。
/// 2. 若存在则沿用，若不存在则按配置算法生成一个新的全局唯一 ID。
/// 3. 将该 ID 注入进配置的请求头中，向上游服务透传，并同步注入进响应头，
///    供客户端从响应中读取 ID 以便关联后续日志和客服工单。
pub struct RequestIdPlugin {
    /// 请求头名称，默认为 "X-Request-ID"
    header_name: http::header::HeaderName,
    /// ID 生成算法
    algorithm: IdAlgorithm,
}

impl RequestIdPlugin {
    pub fn new(header_name: String, algorithm: IdAlgorithm) -> anyhow::Result<Self> {
        let h_name = http::header::HeaderName::from_str(&header_name)?;
        Ok(Self {
            header_name: h_name,
            algorithm,
        })
    }
}
impl GatewayPlugin for RequestIdPlugin {
    fn name(&self) -> &str {
        "RequestId"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 1. 检查请求中是否已存在请求 ID（借用 &str 比对）
            let existing_id = session
                .req_header()
                .headers
                .get(&self.header_name)
                .and_then(|v| v.to_str().ok());

            let request_id = if let Some(id) = existing_id {
                // 沿用上游或客户端传入的 ID，保障链路完整性
                // 转换为所有权的 String，以便解开对 session 的不可变借用以注入头部
                log::debug!("RequestId 插件：检测到已有请求 ID，沿用 [{}]", id);
                id.to_string()
            } else {
                // 按配置算法生成全局唯一新 ID
                let new_id = self.algorithm.generate();
                log::debug!("RequestId 插件：生成新的请求 ID [{}]", new_id);
                new_id
            };

            // 2. 将请求 ID 注入请求头（确保上游服务始终能读取到 ID，直接使用 precompiled 的 header_name）
            session
                .req_header_mut()
                .insert_header(self.header_name.clone(), request_id.as_str())
                .map_err(|e| anyhow::anyhow!("RequestId 插件注入请求头失败: {:?}", e))?;

            Ok(PluginAction::Continue)
        })())
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        // 从请求头中读取 Request-ID(已由 request_filter 注入或沿用),
        // 注入到响应头供客户端关联日志与客服工单。
        if let Some(id) = session
            .req_header()
            .headers
            .get(&self.header_name)
            .and_then(|v| v.to_str().ok())
        {
            if let Ok(hv) = HeaderValue::from_str(id) {
                upstream_response.insert_header(self.header_name.clone(), hv)?;
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct RequestIdConfig {
    /// 请求 ID 所使用的 HTTP 头名称，默认为 "X-Request-ID"
    pub header_name: Option<String>,
    /// ID 生成算法，可选 "uuid"（含横杠）或 "short_uuid"（无横杠），默认 "uuid"
    pub algorithm: Option<IdAlgorithm>,
}

impl GatewayPluginWithConfig for RequestIdPlugin {
    type Config = RequestIdConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let header_name = config
            .header_name
            .unwrap_or_else(|| "X-Request-ID".to_string());
        let _ = http::header::HeaderName::from_str(&header_name)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(RequestIdPlugin::new(
            config
                .header_name
                .unwrap_or_else(|| "X-Request-ID".to_string()),
            config.algorithm.unwrap_or_default(),
        )?))
    }
}

crate::register_plugin!(
    RequestIdPlugin,
    "RequestId",
    "链路唯一标识 (RequestId)",
    "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
    "security"
);
