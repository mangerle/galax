use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use http::HeaderValue;
use http::header::HeaderName;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Clone, Debug)]
pub struct ApiKeyItem {
    pub key: String,
    pub client_id: String,
}

#[derive(Deserialize, Debug)]
pub struct ApiKeyConfig {
    /// 允许的 API Key 规则列表
    pub keys: Vec<ApiKeyItem>,
    /// 从请求头提取 API Key 的 Header 键列表（默认 `["X-API-Key", "api-key"]`）
    #[serde(default)]
    pub header_names: Option<Vec<String>>,
    /// 从 URL Query 参数提取 API Key 的参数名列表（默认 `["api_key", "apikey"]`）
    #[serde(default)]
    pub query_names: Option<Vec<String>>,
    /// 验证通过后向下游注入 Consumer/Client 标识的 Header 键名（如 `"X-Consumer-Id"`，可选）
    #[serde(default)]
    pub inject_client_header: Option<String>,
    /// 转发给上游前是否从 Header 中剥离 API Key（默认 `true`）
    #[serde(default = "default_true")]
    pub hide_credentials: bool,
}

pub struct ApiKeyPlugin {
    key_map: HashMap<String, String>,
    header_names: Vec<(HeaderName, String)>,
    query_names: Vec<String>,
    inject_client_header: Option<(HeaderName, String)>,
    hide_credentials: bool,
}

enum ApiKeySource {
    Header(HeaderName),
    Query,
}

enum AuthResult<'a> {
    Success {
        client_id: &'a str,
        source: ApiKeySource,
    },
    InvalidKey,
    MissingKey,
}

impl ApiKeyPlugin {
    pub fn new(config: ApiKeyConfig) -> anyhow::Result<Self> {
        if config.keys.is_empty() {
            anyhow::bail!("ApiKey 插件必须包含至少一条 key 配置");
        }

        let mut key_map = HashMap::with_capacity(config.keys.len());
        for item in config.keys {
            if item.key.trim().is_empty() {
                anyhow::bail!("ApiKey 配置中的 key 不能为空");
            }
            key_map.insert(item.key, item.client_id);
        }

        let raw_headers = config
            .header_names
            .unwrap_or_else(|| vec!["X-API-Key".to_string(), "api-key".to_string()]);
        let mut header_names = Vec::with_capacity(raw_headers.len());
        for h in raw_headers {
            let hn = HeaderName::from_str(&h)
                .map_err(|e| anyhow::anyhow!("无效的 Header 名称 [{}]: {}", h, e))?;
            header_names.push((hn, h));
        }

        let query_names = config
            .query_names
            .unwrap_or_else(|| vec!["api_key".to_string(), "apikey".to_string()]);

        let inject_client_header = if let Some(ref h_name) = config.inject_client_header {
            let hn = HeaderName::from_str(h_name)
                .map_err(|e| anyhow::anyhow!("无效的注入 Header 名称 [{}]: {}", h_name, e))?;
            Some((hn, h_name.clone()))
        } else {
            None
        };

        Ok(Self {
            key_map,
            header_names,
            query_names,
            inject_client_header,
            hide_credentials: config.hide_credentials,
        })
    }

    /// 提取并验证 API Key（支持多值 Header 与 URL Query Percent-Decoding）
    fn authenticate<'a>(&'a self, session: &Session) -> AuthResult<'a> {
        let headers = &session.req_header().headers;

        // 1. 优先从 Header 检索匹配（使用 get_all 兼容多 Header 值场景）
        for (hn, _raw_name) in &self.header_names {
            for h_val in headers.get_all(hn) {
                if let Ok(val_str) = h_val.to_str() {
                    let val = val_str.trim();
                    if !val.is_empty() {
                        return match self.key_map.get(val) {
                            Some(client_id) => AuthResult::Success {
                                client_id: client_id.as_str(),
                                source: ApiKeySource::Header(hn.clone()),
                            },
                            None => AuthResult::InvalidKey,
                        };
                    }
                }
            }
        }

        // 2. 其次从 Query 参数检索匹配（包含 Percent-Decoding 还原）
        if let Some(query) = session.req_header().uri.query() {
            for q_name in &self.query_names {
                if let Some(val) = parse_query_value(query, q_name) {
                    return match self.key_map.get(val.as_ref()) {
                        Some(client_id) => AuthResult::Success {
                            client_id: client_id.as_str(),
                            source: ApiKeySource::Query,
                        },
                        None => AuthResult::InvalidKey,
                    };
                }
            }
        }

        AuthResult::MissingKey
    }
}

/// 解析 URL Query 参数并执行 Percent-Decoding (URL 解码)
fn parse_query_value<'a>(query: &'a str, name: &str) -> Option<Cow<'a, str>> {
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == name {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

#[async_trait]
impl GatewayPlugin for ApiKeyPlugin {
    fn name(&self) -> &str {
        "ApiKey"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let (client_id, source) = match self.authenticate(session) {
            AuthResult::Success { client_id, source } => (client_id, source),
            AuthResult::InvalidKey => {
                ctx.short_circuited = true;
                return Ok(PluginAction::reject(401, "UNAUTHORIZED", "API Key 无效"));
            }
            AuthResult::MissingKey => {
                ctx.short_circuited = true;
                return Ok(PluginAction::reject(401, "UNAUTHORIZED", "API Key 缺失"));
            }
        };

        // 若配置了剥离凭证，将凭证从 Header 中移除
        if self.hide_credentials {
            if let ApiKeySource::Header(ref hn) = source {
                session.req_header_mut().headers.remove(hn);
            }
        }

        // 若配置了注入下游 Header，清除客户端可能伪造的同名头，并注入 client_id
        if let Some((ref hn, _)) = self.inject_client_header {
            let req_headers = &mut session.req_header_mut().headers;
            req_headers.remove(hn);
            if let Ok(hv) = HeaderValue::from_str(client_id) {
                req_headers.insert(hn.clone(), hv);
            }
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for ApiKeyPlugin {
    type Config = ApiKeyConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<ApiKeyPlugin>::new("ApiKey") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_key_plugin_creation() {
        let config = ApiKeyConfig {
            keys: vec![ApiKeyItem {
                key: "key-abc".to_string(),
                client_id: "client-1".to_string(),
            }],
            header_names: None,
            query_names: None,
            inject_client_header: Some("X-Consumer-Id".to_string()),
            hide_credentials: true,
        };

        let plugin = ApiKeyPlugin::new(config).unwrap();
        assert_eq!(plugin.key_map.get("key-abc"), Some(&"client-1".to_string()));
    }

    #[test]
    fn test_parse_query_value_percent_decoding() {
        let query = "api_key=hello%20world&foo=bar";
        let val = parse_query_value(query, "api_key").unwrap();
        assert_eq!(val.as_ref(), "hello world");
    }
}
