use std::sync::Arc;

use bytes::Bytes;
use http::HeaderValue;
use http::header::HeaderName;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use uuid::Uuid;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

use galax_plugin_schema::parse_header_name;
pub use galax_plugin_schema::request_id::*;

/// 按配置算法在栈缓冲区内生成全局唯一请求 ID 并直接构造 [`HeaderValue`]。
///
/// # 设计原理（Why）
/// 相比 `Uuid::to_string()` 再经 `HeaderValue::from_str`，利用 `Uuid::encode_buffer()` 在
/// 栈上编码 ASCII 字节并直接构造 `HeaderValue`，省去每请求一次中间 `String` 堆分配。
#[inline]
fn generate_request_id_header(algorithm: IdAlgorithm) -> Result<HeaderValue, String> {
    let id = Uuid::new_v4();
    let mut buf = Uuid::encode_buffer();
    let encoded: &str = match algorithm {
        IdAlgorithm::Uuid => id.hyphenated().encode_lower(&mut buf),
        IdAlgorithm::ShortUuid => id.simple().encode_lower(&mut buf),
    };
    HeaderValue::from_bytes(encoded.as_bytes()).map_err(|e| format!("编码 RequestId 头值失败: {e}"))
}

/// 请求 ID 插件（可观测性 - 链路追踪基础设施）
///
/// 工作原理：
/// 1. 在 `request_filter` 阶段，检查请求头中是否已存在请求 ID。
/// 2. 若存在则沿用，若不存在则按配置算法在栈缓冲区生成新 ID 并注入请求头。
/// 3. 在 `response_filter` 阶段直接浅拷贝已有 `HeaderValue`（`Bytes` 引用计数递增，零新堆分配、
///    零二次 UTF-8 与合法性校验）写入响应头，供客户端关联日志与客服工单。
pub struct RequestIdPlugin {
    /// 请求头名称，默认为 "X-Request-ID"
    header_name: HeaderName,
    /// 预编码共享头名，写入请求/响应头时避免重复复制头名字节。
    case_name: Bytes,
    /// ID 生成算法
    algorithm: IdAlgorithm,
}

impl RequestIdPlugin {
    pub fn new(header_name: String, algorithm: IdAlgorithm) -> anyhow::Result<Self> {
        let h_name = parse_header_name(&header_name, "RequestId header_name")?;
        let case_name = super::shared_header_name_bytes(&h_name);
        Ok(Self {
            header_name: h_name,
            case_name,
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

    fn supports_local_response_filter(&self) -> bool {
        true
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 1. 请求头已携带合法 Request-ID 时直接原样透传（零 String 分配、零头重建与二次插表）
            if let Some(existing) = session.req_header().headers.get(&self.header_name) {
                if log::log_enabled!(log::Level::Debug)
                    && let Ok(s) = existing.to_str()
                {
                    log::debug!("RequestId 插件：检测到已有请求 ID，沿用 [{}]", s);
                }
                return Ok(PluginAction::Continue);
            }

            // 2. 在栈缓冲区生成新 ID 并直接构造 HeaderValue 注入预编译请求头
            let new_hv = generate_request_id_header(self.algorithm)
                .map_err(|e| crate::PluginError::execution(self.name(), "request_filter", e))?;
            if log::log_enabled!(log::Level::Debug)
                && let Ok(s) = new_hv.to_str()
            {
                log::debug!("RequestId 插件：生成新的请求 ID [{}]", s);
            }
            session
                .req_header_mut()
                .insert_header(self.case_name.clone(), new_hv)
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
        // 直接复用请求头中已构造并校验通过的 HeaderValue（Bytes 浅克隆，零额外分配与校验）
        if let Some(hv) = session.req_header().headers.get(&self.header_name).cloned() {
            upstream_response
                .insert_header(self.case_name.clone(), hv)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PluginState, RequestCoreView};

    #[tokio::test]
    async fn test_request_id_generates_and_propagates_to_response() {
        let plugin = RequestIdPlugin::new("X-Request-Id".to_string(), IdAlgorithm::Uuid).unwrap();
        let mut session = crate::impls::test_support::mock_session(
            b"GET /items HTTP/1.1\r\nHost: example.com\r\n\r\n",
        )
        .await;
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);

        let action = plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert!(matches!(action, PluginAction::Continue));

        let req_id = session
            .req_header()
            .headers
            .get(&plugin.header_name)
            .and_then(|v| v.to_str().ok())
            .expect("应已注入请求头 X-Request-Id")
            .to_string();
        assert_eq!(req_id.len(), 36);

        let mut resp = ResponseHeader::build(200, None).unwrap();
        plugin
            .response_filter(&mut session, &mut resp, &mut ctx)
            .unwrap();
        let resp_id = resp
            .headers
            .get(&plugin.header_name)
            .and_then(|v| v.to_str().ok());
        assert_eq!(resp_id, Some(req_id.as_str()));
    }

    #[tokio::test]
    async fn test_request_id_preserves_existing_and_supports_short_uuid() {
        let plugin =
            RequestIdPlugin::new("X-Request-Id".to_string(), IdAlgorithm::ShortUuid).unwrap();
        let mut session = crate::impls::test_support::mock_session(
            b"GET /items HTTP/1.1\r\nHost: example.com\r\nX-Request-Id: client-trace-42\r\n\r\n",
        )
        .await;
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);

        plugin
            .request_filter(&mut session, &mut ctx)
            .resolve()
            .await
            .unwrap();
        let mut resp = ResponseHeader::build(200, None).unwrap();
        plugin
            .response_filter(&mut session, &mut resp, &mut ctx)
            .unwrap();
        assert_eq!(
            resp.headers
                .get(&plugin.header_name)
                .and_then(|v| v.to_str().ok()),
            Some("client-trace-42")
        );

        let short_hv = generate_request_id_header(IdAlgorithm::ShortUuid).unwrap();
        assert_eq!(short_hv.as_bytes().len(), 32);
    }
}
