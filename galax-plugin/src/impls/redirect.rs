use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

pub struct RedirectPlugin {
    status: u16,
    /// 预编译的 Location 响应头表,避免每请求分配 HashMap + String。
    precompiled_headers: HashMap<String, String>,
}

impl RedirectPlugin {
    pub fn new(status: u16, location: String) -> Self {
        let precompiled_headers = HashMap::from([("Location".to_string(), location)]);
        Self {
            status,
            precompiled_headers,
        }
    }
}

#[async_trait]
impl GatewayPlugin for RedirectPlugin {
    fn name(&self) -> &str {
        "Redirect"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let _ = session;
        log::debug!("Redirect 插件触发，状态码: {}", self.status);

        Ok(PluginAction::ShortCircuit {
            status: self.status,
            body: bytes::Bytes::new(),
            headers: Some(self.precompiled_headers.clone()),
            reason: Some(format!("重定向到目标地址 (状态码: {})", self.status)),
        })
    }
}

#[derive(Deserialize)]
pub struct RedirectConfig {
    pub status: Option<u16>,
    pub location: String,
}

impl GatewayPluginWithConfig for RedirectPlugin {
    type Config = RedirectConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let status = config.status.unwrap_or(302);
        if !(300..=399).contains(&status) {
            return Err(anyhow::anyhow!(
                "重定向状态码必须为 3xx 范围，例如 301, 302, 307, 308"
            ));
        }
        // 构建期校验 Location 为合法 Header 值:含 CR/LF 等控制字符的配置
        // 若留到运行期,响应头会被静默丢弃,重定向直接失效
        http::HeaderValue::from_str(&config.location)
            .map_err(|e| anyhow::anyhow!("Location 头值非法(不能包含 CR/LF 等控制字符): {e}"))?;
        Ok(Arc::new(RedirectPlugin::new(status, config.location)))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RedirectPlugin>::new("Redirect") as &'static dyn PluginCreator
}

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
