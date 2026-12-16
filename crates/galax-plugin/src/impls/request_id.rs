use http::HeaderValue;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::sync::Arc;
use uuid::Uuid;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

use galax_plugin_schema::parse_header_name;
pub use galax_plugin_schema::request_id::*;

/// 按配置算法生成全局唯一请求 ID（UUID 生成属于运行期行为，保留在插件侧）。
fn generate_request_id(algorithm: IdAlgorithm) -> String {
    match algorithm {
        IdAlgorithm::Uuid => Uuid::new_v4().to_string(),
        IdAlgorithm::ShortUuid => Uuid::new_v4().simple().to_string(),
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
        let h_name = parse_header_name(&header_name, "RequestId header_name")?;
        Ok(Self {
            header_name: h_name,
            algorithm,
        })
    }
}
impl GatewayPlugin for RequestIdPlugin {
    fn name(&self) -> &'static str {
        META.name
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
            // 1. 请求头已携带合法 Request-ID 时直接原样透传（零 String 分配、零头重建与二次插表）
            if let Some(existing) = session
                .req_header()
                .headers
                .get(&self.header_name)
                .and_then(|v| v.to_str().ok())
            {
                log::debug!("RequestId 插件：检测到已有请求 ID，沿用 [{}]", existing);
                return Ok(PluginAction::Continue);
            }

            // 2. 按配置算法生成全局唯一新 ID 并注入预编译请求头
            let new_id = generate_request_id(self.algorithm);
            log::debug!("RequestId 插件：生成新的请求 ID [{}]", new_id);
            session
                .req_header_mut()
                .insert_header(self.header_name.clone(), new_id.as_str())
                .map_err(|e| {
                    crate::PluginError::execution(
                        self.name(),
                        "request_filter",
                        format!("RequestId 插件注入请求头失败: {e:?}"),
                    )
                })?;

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
            && let Ok(hv) = HeaderValue::from_str(id)
        {
            upstream_response
                .insert_header(self.header_name.clone(), hv)
                .map_err(|e| {
                    crate::PluginError::execution(
                        self.name(),
                        "response_filter",
                        format!("RequestId 插件注入响应头失败: {e:?}"),
                    )
                })?;
        }
        Ok(())
    }
}

impl GatewayPluginWithConfig for RequestIdPlugin {
    type Config = RequestIdConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(
            RequestIdPlugin::new(
                config
                    .header_name
                    .unwrap_or_else(|| "X-Request-ID".to_string()),
                config.algorithm.unwrap_or_default(),
            )
            .map_err(|error| crate::PluginError::construction(META.name, error))?,
        ))
    }
}

crate::register_plugin!(RequestIdPlugin, galax_plugin_schema::request_id::META);
