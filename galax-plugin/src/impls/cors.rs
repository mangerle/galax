use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;

/// 响应侧需要统一收口的 CORS 头(Origin 不被允许时逐一剥离)。
/// 覆盖全部浏览器会读的 CORS 相关响应头,漏剥离任一个都可能构成绕过面。
const CORS_RESPONSE_HEADERS: &[&str] = &[
    "Access-Control-Allow-Origin",
    "Access-Control-Allow-Credentials",
    "Access-Control-Allow-Methods",
    "Access-Control-Allow-Headers",
    "Access-Control-Expose-Headers",
    "Access-Control-Max-Age",
    "Access-Control-Allow-Private-Network",
];

/// 剥离上游响应中的全部 CORS 头(Origin 不被允许时调用)。
/// 独立成函数以便单测覆盖剥离面(构造 Session 成本高,response_filter 不易直接测)。
fn strip_cors_headers(headers: &mut ResponseHeader) {
    for name in CORS_RESPONSE_HEADERS {
        headers.remove_header(*name);
    }
}

pub struct CorsPlugin {
    /// 配置的允许来源列表,构建期预处理为 HashSet 以支持 O(1) 查找。
    /// 旧实现用 Vec + 线性扫描,配 N 个 origin 时每请求 O(N) 字符串比较。
    allow_origins_set: HashSet<String>,
    is_wildcard: bool,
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

        let is_wildcard = allow_origins.iter().any(|o| o == "*");
        let allow_origins_set: HashSet<String> = allow_origins
            .iter()
            .map(|o| o.to_ascii_lowercase())
            .collect();

        Self {
            allow_origins_set,
            is_wildcard,
            precompiled_allow_methods,
            precompiled_allow_headers,
            precompiled_allow_credentials,
            precompiled_max_age,
        }
    }

    fn resolve_allowed_origin(&self, request_origin: Option<&str>) -> Option<http::HeaderValue> {
        let is_wildcard = self.is_wildcard;
        let credentials_enabled = self.precompiled_allow_credentials.is_some();

        match request_origin {
            Some(origin) => {
                if is_wildcard {
                    if credentials_enabled {
                        // 规范合规要求：当 allow_credentials 为 true 时，Access-Control-Allow-Origin 不能是通配符 *
                        // 必须返回当前请求的具体 origin
                        http::HeaderValue::from_str(origin).ok()
                    } else {
                        Some(http::HeaderValue::from_static("*"))
                    }
                } else if self.is_origin_allowed(origin) {
                    http::HeaderValue::from_str(origin).ok()
                } else {
                    None
                }
            }
            None => {
                // 如果请求本身无 Origin 头，但在配置中有通配符，可以下发 *
                if is_wildcard && !credentials_enabled {
                    Some(http::HeaderValue::from_static("*"))
                } else {
                    None
                }
            }
        }
    }

    #[inline]
    fn is_origin_allowed(&self, origin: &str) -> bool {
        let mut buf = [0u8; 256];
        if origin.len() <= buf.len() {
            buf[..origin.len()].copy_from_slice(origin.as_bytes());
            buf[..origin.len()].make_ascii_lowercase();
            std::str::from_utf8(&buf[..origin.len()])
                .is_ok_and(|lower| self.allow_origins_set.contains(lower))
        } else {
            self.allow_origins_set
                .contains(&origin.to_ascii_lowercase())
        }
    }
}
impl GatewayPlugin for CorsPlugin {
    fn name(&self) -> &str {
        "Cors"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::RESPONSE_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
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
                    let mut cors_headers = vec![
                        (
                            "Access-Control-Allow-Origin".to_string(),
                            origin.to_str().unwrap_or("").to_string(),
                        ),
                        // Vary: Origin 让浏览器/CDN 按 Origin 区分预检响应缓存,
                        // 防止 origin A 的预检结果被复用给 origin B(缓存毒化)
                        ("Vary".to_string(), "Origin".to_string()),
                    ];

                    if let Some(ref methods) = self.precompiled_allow_methods {
                        cors_headers.push((
                            "Access-Control-Allow-Methods".to_string(),
                            methods.to_str().unwrap_or("").to_string(),
                        ));
                    }
                    if let Some(ref headers) = self.precompiled_allow_headers {
                        cors_headers.push((
                            "Access-Control-Allow-Headers".to_string(),
                            headers.to_str().unwrap_or("").to_string(),
                        ));
                    }
                    if self.precompiled_allow_credentials.is_some() {
                        cors_headers.push((
                            "Access-Control-Allow-Credentials".to_string(),
                            "true".to_string(),
                        ));
                    }
                    if let Some(ref max_age) = self.precompiled_max_age {
                        cors_headers.push((
                            "Access-Control-Max-Age".to_string(),
                            max_age.to_str().unwrap_or("").to_string(),
                        ));
                    }

                    log::debug!("Cors 插件拦截 OPTIONS 预检请求并执行短路返回");
                    Ok(PluginAction::ShortCircuit {
                        status: 204, // 预检响应一般为 204 No Content
                        body: bytes::Bytes::new(),
                        headers: Some(cors_headers.into()),
                        reason: Some("CORS 预检请求(OPTIONS)正常响应".to_string()),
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
        })())
    }

    fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let request_origin = session
            .req_header()
            .headers
            .get("Origin")
            .and_then(|v| v.to_str().ok());
        let allowed_origin = self.resolve_allowed_origin(request_origin);

        // 无论 Origin 是否命中,网关都必须是 CORS 响应头的唯一权威,先统一剥离
        // 上游自带的全部 CORS 头再插入本插件的头:
        // - Origin 不命中:上游可能自行返回 Access-Control-Allow-Origin: *(或
        //   回显任意 Origin),不剥离则恶意站点发一个简单请求(无需预检)即可被
        //   浏览器判定跨域放行,网关配置的 CORS 限制被完全绕过;
        // - Origin 命中:insert_header 只覆盖同名头,上游未被我方配置覆盖的
        //   Access-Control-Allow-Credentials: true / Expose-Headers / Max-Age
        //   等会原样透传,浏览器按上游口径放行凭据跨域——与网关配置冲突。
        strip_cors_headers(upstream_response);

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

fn validate_cors_config(config: &CorsConfig) -> anyhow::Result<()> {
    // `*` 与 allow_credentials 是危险组合:resolve_allowed_origin 会把任意 Origin
    // 原样回显并携带 Access-Control-Allow-Credentials: true(规范禁止通配符+凭据,
    // 只能回显具体 origin),等于任何站点都能带凭据读取网关响应——cookie/JWT 类
    // 跨域 API 直接暴露。构建期拒绝,要求运维显式枚举来源域名。
    if config.allow_credentials == Some(true) && config.allow_origins.iter().any(|o| o == "*") {
        anyhow::bail!(
            "Cors 插件配置非法:allow_origins 含通配符 * 时不允许同时开启 allow_credentials,请显式枚举来源域名"
        );
    }
    Ok(())
}

impl GatewayPluginWithConfig for CorsPlugin {
    type Config = CorsConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        validate_cors_config(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        validate_cors_config(&config)?;
        Ok(Arc::new(CorsPlugin::new(
            config.allow_origins,
            config.allow_methods,
            config.allow_headers,
            config.allow_credentials,
            config.max_age,
        )))
    }
}

crate::register_plugin!(
    CorsPlugin,
    "Cors",
    "跨域配置 (Cors)",
    "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
    "security"
);

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归:Origin 不被允许时,上游自带的 CORS 响应头必须全部剥离——
    /// 否则上游回显的 Access-Control-Allow-Origin: * 会绕过网关的 CORS 限制。
    #[test]
    fn test_strip_cors_headers_removes_all_cors_headers() {
        let mut headers = ResponseHeader::build(200, None).unwrap();
        for name in CORS_RESPONSE_HEADERS {
            headers.insert_header(*name, "any").unwrap();
        }
        // 非 CORS 头不受影响
        headers
            .insert_header("Content-Type", "application/json")
            .unwrap();
        headers.insert_header("X-Upstream", "v1").unwrap();

        strip_cors_headers(&mut headers);

        for name in CORS_RESPONSE_HEADERS {
            assert!(
                headers.headers.get(*name).is_none(),
                "CORS 头 [{}] 必须被剥离",
                name
            );
        }
        assert!(
            headers.headers.get("Content-Type").is_some(),
            "非 CORS 头不得被误删"
        );
        assert!(
            headers.headers.get("X-Upstream").is_some(),
            "非 CORS 头不得被误删"
        );
    }
}
