use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::collections::HashMap;

/// 修改/设置响应头的后置插件（若已存在同名头则进行覆盖）。
pub struct SetResponseHeaderPlugin {
    pub headers: Vec<(http::header::HeaderName, http::header::HeaderValue)>,
}

impl SetResponseHeaderPlugin {
    pub fn new(headers_map: HashMap<String, String>) -> anyhow::Result<Self> {
        let headers = crate::traits::parse_header_map(headers_map)?;
        Ok(Self { headers })
    }
}

#[async_trait]
impl GatewayPlugin for SetResponseHeaderPlugin {
    fn name(&self) -> &str {
        "SetResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        for (header_name, header_value) in &self.headers {
            // 必须用 insert_header 同步更新 header_name_map 与 HeaderMap,
            // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
            upstream_response
                .insert_header(header_name.clone(), header_value.clone())
                .map_err(|e| anyhow::anyhow!("设置响应头 [{}] 失败: {:?}", header_name, e))?;
        }
        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct SetResponseHeaderConfig {
    pub headers: HashMap<String, String>,
}

impl GatewayPluginWithConfig for SetResponseHeaderPlugin {
    type Config = SetResponseHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        let plugin = SetResponseHeaderPlugin::new(config.headers)?;
        Ok(std::sync::Arc::new(plugin))
    }
}

inventory::submit! {
    &AutoPluginCreator::<SetResponseHeaderPlugin>::new("SetResponseHeader") as &'static dyn PluginCreator
}
