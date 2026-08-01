use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

pub struct CorsPlugin {
    allow_origins: Vec<String>,
    allow_credentials: Option<bool>,
    max_age: Option<u32>,
    precompiled_allow_methods: Option<http::HeaderValue>,
    precompiled_allow_headers: Option<http::HeaderValue>,
    precompiled_allow_credentials: Option<http::HeaderValue>,
    precompiled_max_age: Option<http::HeaderValue>,
}

impl CorsPlugin {
    pub fn new(
        allow_origins: Vec<String>,
        allow_methods: Vec<String>,
        allow_headers: Vec<String>,
        allow_credentials: Option<bool>,
        max_age: Option<u32>,
    ) -> Self {
        let precompiled_allow_methods = (!allow_methods.is_empty())
            .then(|| http::HeaderValue::from_str(&allow_methods.join(", ")).ok())
            .flatten();
        let precompiled_allow_headers = (!allow_headers.is_empty())
            .then(|| http::HeaderValue::from_str(&allow_headers.join(", ")).ok())
            .flatten();
        let precompiled_allow_credentials = if allow_credentials == Some(true) {
            Some(http::HeaderValue::from_static("true"))
        } else {
            None
        };
        let precompiled_max_age =
            max_age.and_then(|age| http::HeaderValue::from_str(&age.to_string()).ok());

        Self {
            allow_origins,
            allow_credentials,
            max_age,
            precompiled_allow_methods,
            precompiled_allow_headers,
            precompiled_allow_credentials,
            precompiled_max_age,
        }
    }

    // 辅助函数：根据请求的 Origin 头，计算最合适的 Access-Control-Allow-Origin 值
    fn resolve_allowed_origin(&self, request_origin: Option<&str>) -> Option<http::HeaderValue> {
        let is_wildcard = self.allow_origins.iter().any(|o| o == "*");

        match request_origin {
            Some(origin) => {
                if is_wildcard {
                    if self.allow_credentials == Some(true) {
                        // 规范合规要求：当 allow_credentials 为 true 时，Access-Control-Allow-Origin 不能是通配符 *
                        // 必须返回当前请求的具体 origin
                        http::HeaderValue::from_str(origin).ok()
                    } else {
                        Some(http::HeaderValue::from_static("*"))
                    }
                } else if self
                    .allow_origins
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(origin))
                {
                    http::HeaderValue::from_str(origin).ok()
                } else {
                    None
                }
            }
            None => {
                // 如果请求本身无 Origin 头，但在配置中有通配符，可以下发 *
                if is_wildcard && self.allow_credentials != Some(true) {
                    Some(http::HeaderValue::from_static("*"))
                } else {
                    None
                }
            }
        }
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
            return if let Some(origin) = allowed_origin {
                let mut cors_headers = HashMap::new();
                cors_headers.insert(
                    "Access-Control-Allow-Origin".to_string(),
                    origin.to_str().unwrap_or("").to_string(),
                );
                // Vary: Origin 让浏览器/CDN 按 Origin 区分预检响应缓存,
                // 防止 origin A 的预检结果被复用给 origin B(缓存毒化)
                cors_headers.insert("Vary".to_string(), "Origin".to_string());

                if let Some(ref methods) = self.precompiled_allow_methods {
                    cors_headers.insert(
                        "Access-Control-Allow-Methods".to_string(),
                        methods.to_str().unwrap_or("").to_string(),
                    );
                }
                if let Some(ref headers) = self.precompiled_allow_headers {
                    cors_headers.insert(
                        "Access-Control-Allow-Headers".to_string(),
                        headers.to_str().unwrap_or("").to_string(),
                    );
                }
                if self.allow_credentials == Some(true) {
                    cors_headers.insert(
                        "Access-Control-Allow-Credentials".to_string(),
                        "true".to_string(),
                    );
                }
                if let Some(age) = self.max_age {
                    cors_headers.insert("Access-Control-Max-Age".to_string(), age.to_string());
                }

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

        if let Some(origin_val) = allowed_origin {
            // 使用 insert_header 写入响应头，避免绕过 CaseMap 导致 panic
            upstream_response
                .insert_header(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val)
                .map_err(|e| anyhow::anyhow!("插入 Access-Control-Allow-Origin 失败: {:?}", e))?;

            // Vary: Origin 防止代理/浏览器把 origin A 的响应缓存复用给 origin B。
            // 用 append 而非 insert:上游可能已有 Vary(如 Accept-Encoding),
            // insert 会整体覆盖丢失,append 多行 Vary 按 RFC 7231 等价于逗号合并
            upstream_response
                .append_header(http::header::VARY, http::HeaderValue::from_static("Origin"))
                .map_err(|e| anyhow::anyhow!("追加 Vary: Origin 失败: {:?}", e))?;

            if let Some(ref methods) = self.precompiled_allow_methods {
                upstream_response
                    .insert_header(http::header::ACCESS_CONTROL_ALLOW_METHODS, methods.clone())
                    .map_err(|e| {
                        anyhow::anyhow!("插入 Access-Control-Allow-Methods 失败: {:?}", e)
                    })?;
            }

            if let Some(ref headers) = self.precompiled_allow_headers {
                upstream_response
                    .insert_header(http::header::ACCESS_CONTROL_ALLOW_HEADERS, headers.clone())
                    .map_err(|e| {
                        anyhow::anyhow!("插入 Access-Control-Allow-Headers 失败: {:?}", e)
                    })?;
            }

            if let Some(ref creds) = self.precompiled_allow_credentials {
                upstream_response
                    .insert_header(
                        http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                        creds.clone(),
                    )
                    .map_err(|e| {
                        anyhow::anyhow!("插入 Access-Control-Allow-Credentials 失败: {:?}", e)
                    })?;
            }

            if let Some(ref max_age) = self.precompiled_max_age {
                upstream_response
                    .insert_header(http::header::ACCESS_CONTROL_MAX_AGE, max_age.clone())
                    .map_err(|e| anyhow::anyhow!("插入 Access-Control-Max-Age 失败: {:?}", e))?;
            }
        }

        Ok(())
    }
}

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
