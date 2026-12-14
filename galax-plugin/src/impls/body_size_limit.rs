use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginErrorPolicy,
    PluginPhase, PluginPhases, ResponseBodyAction,
};
use bytes::Bytes;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::Arc;

/// Body 大小限制插件:流式累计请求体与响应体字节数,超限即截断。
///
/// - **请求体**:有 `Content-Length` 时在 `request_filter` 预判早拦(413);
///   chunked 或伪造头时在 `request_body_filter` 流式累计,超限终止转发。
/// - **响应体**:在 `response_body_filter` 流式累计,超限截断
///   (响应头已发,无法改状态码,仅能终止连接)。
///
/// `max_request_size` / `max_response_size` 均可选,`None` 表示不限该方向。
/// 请求级请求体/响应体累计字节数状态（存放于 `PluginCtx::slot_states` 按槽位隔离）。
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct BodySizeState {
    request_bytes: u64,
    response_bytes: u64,
}

fn accumulate_body_bytes(ctx: &mut PluginCtx, is_request: bool, chunk_len: usize) -> u64 {
    let delta = chunk_len as u64;
    if let Some(state) = ctx.get_state_mut::<BodySizeState>() {
        if is_request {
            state.request_bytes = state.request_bytes.saturating_add(delta);
            state.request_bytes
        } else {
            state.response_bytes = state.response_bytes.saturating_add(delta);
            state.response_bytes
        }
    } else {
        let mut state = BodySizeState::default();
        if is_request {
            state.request_bytes = delta;
        } else {
            state.response_bytes = delta;
        }
        ctx.set_state(state);
        delta
    }
}

pub struct BodySizeLimitPlugin {
    max_request_size: Option<u64>,
    max_response_size: Option<u64>,
}

impl BodySizeLimitPlugin {
    pub fn new(max_request_size: Option<u64>, max_response_size: Option<u64>) -> Self {
        Self {
            max_request_size,
            max_response_size,
        }
    }
}
impl GatewayPlugin for BodySizeLimitPlugin {
    fn name(&self) -> &'static str {
        "BodySizeLimit"
    }

    fn phases(&self) -> PluginPhases {
        let mut phases = PluginPhases::EMPTY;
        if self.max_request_size.is_some() {
            phases = phases | PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER;
        }
        if self.max_response_size.is_some() {
            phases = phases | PluginPhases::RESPONSE_BODY_FILTER;
        }
        phases
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::ResponseBody => PluginErrorPolicy::FailClosed,
            _ => phase.default_error_policy(),
        }
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            // 有 Content-Length 时预判早拦(413);chunked 在 request_body_filter 流式累计
            if let Some(max) = self.max_request_size {
                let content_length = session
                    .req_header()
                    .headers
                    .get("Content-Length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                if let Some(size) = content_length
                    && size > max
                {
                    log::warn!(
                        "BodySizeLimit 插件拦截: 请求体 Content-Length [{}] 超出最大限制 [{}] 字节",
                        size,
                        max
                    );
                    return Ok(PluginAction::reject(
                        413,
                        "Payload Too Large",
                        &format!("请求体大小超出限额，最大允许 {} 字节", max),
                    ));
                }
            }
            Ok(PluginAction::Continue)
        })())
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        _end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            if let Some(max) = self.max_request_size {
                let total = match body {
                    Some(b) => accumulate_body_bytes(ctx, true, b.len()),
                    None => ctx
                        .get_state::<BodySizeState>()
                        .map_or(0, |s| s.request_bytes),
                };
                if total > max {
                    log::warn!(
                        "BodySizeLimit 插件拦截: 请求体累计 [{}] 字节超出限制 [{}] 字节(chunked 或伪造 Content-Length)",
                        total,
                        max
                    );
                    return Ok(PluginAction::reject(
                        413,
                        "Payload Too Large",
                        &format!("请求体大小超出限额，最大允许 {} 字节", max),
                    ));
                }
            }
            Ok(PluginAction::Continue)
        })())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        _end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<ResponseBodyAction> {
        if let Some(max) = self.max_response_size {
            let total = match body {
                Some(b) => accumulate_body_bytes(ctx, false, b.len()),
                None => ctx
                    .get_state::<BodySizeState>()
                    .map_or(0, |s| s.response_bytes),
            };
            if total > max {
                log::warn!(
                    "BodySizeLimit 插件拦截: 响应体累计 [{}] 字节超出限制 [{}] 字节,截断",
                    total,
                    max
                );
                // 响应头已发出，只能截断后续响应体并终止当前下游流。
                return Ok(ResponseBodyAction::Truncate {
                    reason: Cow::Owned(format!(
                        "响应体累计大小 ({} 字节) 超出限制 ({} 字节)",
                        total, max
                    )),
                });
            }
        }
        Ok(ResponseBodyAction::Continue)
    }
}

#[derive(Deserialize)]
pub struct BodySizeLimitConfig {
    /// 请求体最大字节数,可选(None 表示不限)。
    #[serde(default)]
    pub max_request_size: Option<u64>,
    /// 响应体最大字节数,可选(None 表示不限)。
    #[serde(default)]
    pub max_response_size: Option<u64>,
}

impl GatewayPluginWithConfig for BodySizeLimitPlugin {
    type Config = BodySizeLimitConfig;

    fn validate_config(_config: Self::Config) -> crate::PluginResult<()> {
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(BodySizeLimitPlugin::new(
            config.max_request_size,
            config.max_response_size,
        )))
    }
}

crate::register_plugin!(
    BodySizeLimitPlugin,
    "BodySizeLimit",
    "Body 大小限制 (BodySizeLimit)",
    "流式累计请求体与响应体字节数，超出限额即截断。支持 chunked 请求体，防大 body 滥用与 OOM。",
    "security"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_deserialize_both_fields() {
        let cfg: BodySizeLimitConfig =
            serde_json::from_str(r#"{"max_request_size":1024,"max_response_size":2048}"#).unwrap();
        assert_eq!(cfg.max_request_size, Some(1024));
        assert_eq!(cfg.max_response_size, Some(2048));
    }

    #[test]
    fn config_deserialize_all_optional() {
        // 两字段均缺省 -> None(不限该方向)
        let cfg: BodySizeLimitConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.max_request_size, None);
        assert_eq!(cfg.max_response_size, None);
    }

    #[test]
    fn config_deserialize_request_only() {
        let cfg: BodySizeLimitConfig = serde_json::from_str(r#"{"max_request_size":512}"#).unwrap();
        assert_eq!(cfg.max_request_size, Some(512));
        assert_eq!(cfg.max_response_size, None);
    }
}
