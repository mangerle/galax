use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::{GatewayFilter, respond_short_circuit};

/// Token 认证过滤器，用于演示短路流程。
pub struct TokenAuthFilter {
    required_token: String,
}

impl TokenAuthFilter {
    pub fn new(required_token: String) -> Self {
        Self { required_token }
    }
}

#[async_trait]
impl GatewayFilter for TokenAuthFilter {
    fn name(&self) -> &str {
        "TokenAuth"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        let headers = session.req_header();
        let mut authorized = false;
        
        if let Some(auth_str) = headers.headers.get("Authorization").and_then(|val| val.to_str().ok()) {
            authorized = auth_str == format!("Bearer {}", self.required_token);
        }

        if !authorized {
            log::warn!("TokenAuth 过滤器拦截: 凭证无效或缺失");
            // 短路处理，返回 401 Unauthorized 并结束请求
            respond_short_circuit(session, 401, "{\"error\": \"Unauthorized\", \"message\": \"Token 无效或缺失\"}").await?;
            return Ok(false);
        }

        Ok(true)
    }
}

pub struct TokenAuthCreator;

impl crate::traits::FilterCreator for TokenAuthCreator {
    fn filter_name(&self) -> &'static str {
        "TokenAuth"
    }

    fn create(&self, args: &str) -> anyhow::Result<std::sync::Arc<dyn GatewayFilter>> {
        Ok(std::sync::Arc::new(TokenAuthFilter::new(args.to_string())))
    }
}

inventory::submit! {
    &TokenAuthCreator as &'static dyn crate::traits::FilterCreator
}
