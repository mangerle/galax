use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::{GatewayPlugin, PluginAction};

/// Token 认证插件，用于演示短路流程。
pub struct TokenAuthPlugin {
    required_token: String,
}

impl TokenAuthPlugin {
    pub fn new(required_token: String) -> Self {
        Self { required_token }
    }
}

#[async_trait]
impl GatewayPlugin for TokenAuthPlugin {
    fn name(&self) -> &str {
        "TokenAuth"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<PluginAction> {
        let headers = session.req_header();
        let mut authorized = false;
        
        if let Some(auth_str) = headers.headers.get("Authorization").and_then(|val| val.to_str().ok()) {
            authorized = auth_str == format!("Bearer {}", self.required_token);
        }

        if !authorized {
            log::warn!("TokenAuth 插件拦截: 凭证无效或缺失");
            // 声明短路处理，返回 401 Unauthorized
            return Ok(PluginAction::ShortCircuit {
                status: 401,
                body: "{\"error\": \"Unauthorized\", \"message\": \"Token 无效或缺失\"}".to_string(),
                headers: None,
            });
        }

        Ok(PluginAction::Continue)
    }
}

use crate::traits::{GatewayPluginWithConfig, AutoPluginCreator, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct TokenAuthConfig {
    pub token: String,
}

impl GatewayPluginWithConfig for TokenAuthPlugin {
    type Config = TokenAuthConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(TokenAuthPlugin::new(config.token)))
    }
}

inventory::submit! {
    &AutoPluginCreator::<TokenAuthPlugin>::new("TokenAuth") as &'static dyn PluginCreator
}
