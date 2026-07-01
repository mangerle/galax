use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::GatewayPlugin;

/// 路径前缀裁剪插件。
pub struct StripPrefixFilter {
    parts_to_strip: usize,
}

impl StripPrefixFilter {
    pub fn new(parts_to_strip: usize) -> Self {
        Self { parts_to_strip }
    }
}

#[async_trait]
impl GatewayPlugin for StripPrefixFilter {
    fn name(&self) -> &str {
        "StripPrefix"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        let uri = session.req_header().uri.clone();
        let path = uri.path();
        
        // 拆分路径并去除前 N 个部分
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= self.parts_to_strip {
            let new_path = "/".to_string() + &segments[self.parts_to_strip..].join("/");
            
            // 保持 query 部分不变
            let new_uri_str = if let Some(query) = uri.query() {
                format!("{}?{}", new_path, query)
            } else {
                new_path
            };
            
            let new_uri: http::Uri = new_uri_str.parse()?;
            session.req_header_mut().set_uri(new_uri);
            log::info!("StripPrefix 插件成功修改请求 URI 路径为: {}", session.req_header().uri.path());
        }
        
        Ok(true)
    }
}

use crate::traits::{GatewayPluginWithConfig, AutoPluginCreator, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct StripPrefixConfig {
    #[serde(default)]
    pub parts: usize,
}

impl GatewayPluginWithConfig for StripPrefixFilter {
    type Config = StripPrefixConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(StripPrefixFilter::new(config.parts)))
    }
}

inventory::submit! {
    &AutoPluginCreator::<StripPrefixFilter>::new("StripPrefix") as &'static dyn PluginCreator
}
