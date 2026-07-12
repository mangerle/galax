use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::collections::HashMap;

/// 添加响应头的后置插件（若已存在同名头则追加）。
pub struct AddResponseHeaderPlugin {
    pub headers: Vec<(http::header::HeaderName, http::header::HeaderValue)>,
}

impl AddResponseHeaderPlugin {
    pub fn new(headers_map: HashMap<String, String>) -> anyhow::Result<Self> {
        let headers = crate::traits::parse_header_map(headers_map)?;
        Ok(Self { headers })
    }
}

#[async_trait]
impl GatewayPlugin for AddResponseHeaderPlugin {
    fn name(&self) -> &str {
        "AddResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        for (header_name, header_value) in &self.headers {
            // 必须用 append_header 同步更新 header_name_map 与 HeaderMap,
            // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
            upstream_response
                .append_header(header_name.clone(), header_value.clone())
                .map_err(|e| anyhow::anyhow!("追加响应头 [{}] 失败: {:?}", header_name, e))?;
        }
        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddResponseHeaderConfig {
    pub headers: HashMap<String, String>,
}

impl GatewayPluginWithConfig for AddResponseHeaderPlugin {
    type Config = AddResponseHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        let plugin = AddResponseHeaderPlugin::new(config.headers)?;
        Ok(std::sync::Arc::new(plugin))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddResponseHeaderPlugin>::new("AddResponseHeader") as &'static dyn PluginCreator
}
