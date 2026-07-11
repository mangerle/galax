use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::str::FromStr;

/// 添加请求头的前置插件（若已存在同名头则追加）。
pub struct AddRequestHeaderPlugin {
    pub headers: Vec<(http::header::HeaderName, http::header::HeaderValue)>,
}

impl AddRequestHeaderPlugin {
    pub fn new(headers_map: HashMap<String, String>) -> anyhow::Result<Self> {
        let mut headers = Vec::with_capacity(headers_map.len());
        for (k, v) in headers_map {
            let header_name = http::header::HeaderName::from_str(&k)
                .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", k, e))?;
            let header_value = http::header::HeaderValue::from_str(&v)
                .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", v, e))?;
            headers.push((header_name, header_value));
        }
        Ok(Self { headers })
    }
}

#[async_trait]
impl GatewayPlugin for AddRequestHeaderPlugin {
    fn name(&self) -> &str {
        "AddRequestHeader"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        for (header_name, header_value) in &self.headers {
            // 必须用 append_header 同步更新 header_name_map 与 HeaderMap,
            // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
            session
                .req_header_mut()
                .append_header(header_name.clone(), header_value.clone())
                .map_err(|e| anyhow::anyhow!("追加请求头 [{}] 失败: {:?}", header_name, e))?;
        }
        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddRequestHeaderConfig {
    pub headers: HashMap<String, String>,
}

impl GatewayPluginWithConfig for AddRequestHeaderPlugin {
    type Config = AddRequestHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        let plugin = AddRequestHeaderPlugin::new(config.headers)?;
        Ok(std::sync::Arc::new(plugin))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddRequestHeaderPlugin>::new("AddRequestHeader") as &'static dyn PluginCreator
}
