use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use http::HeaderValue;
use http::header::LOCATION;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::Arc;

pub use galax_plugin_schema::redirect::*;

pub struct RedirectPlugin {
    status: u16,
    /// 预编译的 Location 响应头共享切片,避免每请求分配 Vec + String。
    precompiled_headers: crate::ShortCircuitHeaders,
}

impl RedirectPlugin {
    pub fn try_new(status: u16, location: &str) -> anyhow::Result<Self> {
        let value = HeaderValue::from_str(location)
            .map_err(|e| anyhow::anyhow!("Location 头值非法(不能包含 CR/LF 等控制字符): {e}"))?;
        let precompiled_headers = Arc::from(vec![(LOCATION, value)]);
        Ok(Self {
            status,
            precompiled_headers,
        })
    }
}
impl GatewayPlugin for RedirectPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let _ = session;
            log::debug!("Redirect 插件触发，状态码: {}", self.status);

            Ok(PluginAction::ShortCircuit {
                status: self.status,
                body: bytes::Bytes::new(),
                headers: Some(self.precompiled_headers.clone()),
                reason: Some(Cow::Owned(format!(
                    "重定向到目标地址 (状态码: {})",
                    self.status
                ))),
            })
        })
    }
}

impl GatewayPluginWithConfig for RedirectPlugin {
    type Config = RedirectConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let status = validate_redirect_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(
            RedirectPlugin::try_new(status, &config.location)
                .map_err(|error| crate::PluginError::construction(META.name, error))?,
        ))
    }
}

crate::register_plugin!(RedirectPlugin, galax_plugin_schema::redirect::META);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_crlf_in_location() {
        // 含 CR/LF 的 Location 运行期会被静默丢弃,构建期必须拒绝
        let config = RedirectConfig {
            status: Some(302),
            location: "http://example.com/\r\nX-Evil: 1".to_string(),
        };
        assert!(RedirectPlugin::create_with_config(config).is_err());
    }

    #[test]
    fn accepts_normal_location() {
        let config = RedirectConfig {
            status: None,
            location: "https://example.com/path?from=gw".to_string(),
        };
        let plugin = RedirectPlugin::create_with_config(config).expect("合法 Location 应通过");
        assert_eq!(plugin.name(), "Redirect");
    }
}
