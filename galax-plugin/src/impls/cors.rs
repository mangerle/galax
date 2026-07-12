use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

pub struct CorsPlugin {
    allow_origins: Vec<String>,
    allow_credentials: Option<bool>,
    max_age: Option<u32>,
    joined_allow_methods: Option<String>,
    joined_allow_headers: Option<String>,
}

impl CorsPlugin {
    pub fn new(
        allow_origins: Vec<String>,
        allow_methods: Vec<String>,
        allow_headers: Vec<String>,
        allow_credentials: Option<bool>,
        max_age: Option<u32>,
    ) -> Self {
        let joined_allow_methods = if allow_methods.is_empty() {
            None
        } else {
            Some(allow_methods.join(", "))
        };
        let joined_allow_headers = if allow_headers.is_empty() {
            None
        } else {
            Some(allow_headers.join(", "))
        };
        Self {
            allow_origins,
            allow_credentials,
            max_age,
            joined_allow_methods,
            joined_allow_headers,
        }
    }


    // 辅助函数：根据请求的 Origin 头，计算最合适的 Access-Control-Allow-Origin 值
    fn resolve_allowed_origin(&self, request_origin: Option<&str>) -> Option<String> {
        let is_wildcard = self.allow_origins.iter().any(|o| o == "*");

        match request_origin {
            Some(origin) => {
                if is_wildcard {
                    if self.allow_credentials == Some(true) {
                        // 规范合规要求：当 allow_credentials 为 true 时，Access-Control-Allow-Origin 不能是通配符 *
                        // 必须返回当前请求的具体 origin
                        Some(origin.to_string())
                    } else {
                        Some("*".to_string())
                    }
                } else if self
                    .allow_origins
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(origin))
                {
                    Some(origin.to_string())
                } else {
                    None
                }
            }
            None => {
                // 如果请求本身无 Origin 头，但在配置中有通配符，可以下发 *
                if is_wildcard && self.allow_credentials != Some(true) {
                    Some("*".to_string())
                } else {
                    None
                }
            }
        }
    }

    // 构造跨域相关的 HTTP 响应头 Map
    fn build_cors_headers(&self, origin_val: Option<String>) -> HashMap<String, String> {
        let mut headers = HashMap::new();

        if let Some(origin) = origin_val {
            headers.insert("Access-Control-Allow-Origin".to_string(), origin);
        }

        if let Some(methods) = &self.joined_allow_methods {
            headers.insert(
                "Access-Control-Allow-Methods".to_string(),
                methods.clone(),
            );
        }

        if let Some(h_headers) = &self.joined_allow_headers {
            headers.insert(
                "Access-Control-Allow-Headers".to_string(),
                h_headers.clone(),
            );
        }

        if let Some(true) = self.allow_credentials {
            headers.insert(
                "Access-Control-Allow-Credentials".to_string(),
                "true".to_string(),
            );
        }

        if let Some(age) = self.max_age {
            headers.insert("Access-Control-Max-Age".to_string(), age.to_string());
        }

        headers
    }
}


#[async_trait]
impl GatewayPlugin for CorsPlugin {
    fn name(&self) -> &str {
        "Cors"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();
        let method = req_header.method.as_str();

        // 只有当请求方法是 OPTIONS 且包含请求头 Access-Control-Request-Method 时，才作为 CORS 预检请求拦截短路
        let is_preflight = method == "OPTIONS"
            && req_header
                .headers
                .contains_key("Access-Control-Request-Method");

        if is_preflight {
            let request_origin = req_header
                .headers
                .get("Origin")
                .and_then(|v| v.to_str().ok());
            let allowed_origin = self.resolve_allowed_origin(request_origin);

            // 只有当跨域 Origin 被允许时，才下发 CORS 成功响应，否则拒绝
            return if allowed_origin.is_some() {
                let cors_headers = self.build_cors_headers(allowed_origin);
                log::debug!("Cors 插件拦截 OPTIONS 预检请求并执行短路返回");
                Ok(PluginAction::ShortCircuit {
                    status: 204, // 预检响应一般为 204 No Content
                    body: String::new(),
                    headers: Some(cors_headers),
                })
            } else {
                log::warn!("Cors 插件拦截 OPTIONS 预检请求: Origin 不在允许列表中");
                Ok(PluginAction::reject(
                    400,
                    "Bad Request",
                    "CORS Origin 验证失败",
                ))
            };
        }

        Ok(PluginAction::Continue)
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let request_origin = session
            .req_header()
            .headers
            .get("Origin")
            .and_then(|v| v.to_str().ok());
        let allowed_origin = self.resolve_allowed_origin(request_origin);

        if let Some(origin) = allowed_origin {
            let cors_headers = self.build_cors_headers(Some(origin));
            for (k, v) in cors_headers {
                let h_name = http::header::HeaderName::from_str(&k)?;
                let h_val = http::header::HeaderValue::from_str(&v)?;
                // 使用 insert 覆盖上游响应中可能残留的跨域头部，确保网关行为一致
                // 必须用 insert_header 同步更新 header_name_map 与 HeaderMap,
                // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
                upstream_response
                    .insert_header(h_name, h_val)
                    .map_err(|e| anyhow::anyhow!("插入跨域响应头 [{}] 失败: {:?}", k, e))?;
            }
        }

        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct CorsConfig {
    pub allow_origins: Vec<String>,
    pub allow_methods: Vec<String>,
    pub allow_headers: Vec<String>,
    pub allow_credentials: Option<bool>,
    pub max_age: Option<u32>,
}

impl GatewayPluginWithConfig for CorsPlugin {
    type Config = CorsConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(CorsPlugin::new(
            config.allow_origins,
            config.allow_methods,
            config.allow_headers,
            config.allow_credentials,
            config.max_age,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<CorsPlugin>::new("Cors") as &'static dyn PluginCreator
}
