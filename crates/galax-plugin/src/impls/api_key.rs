use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use http::header::HeaderName;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::sync::Arc;

use super::{parse_header_name, query_values, strip_query_credentials};

pub use galax_plugin_schema::api_key::*;

pub struct ApiKeyPlugin {
    key_map: HashMap<String, String>,
    header_names: Vec<HeaderName>,
    query_names: Vec<String>,
    inject_client_header: Option<HeaderName>,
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
    /// 校验 ApiKey 配置字段合法性（无副作用，供启动构建与控制台预检复用）。
    pub fn new(config: ApiKeyConfig) -> anyhow::Result<Self> {
        galax_plugin_schema::api_key::validate_config(&config)?;

        let mut key_map = HashMap::with_capacity(config.keys.len());
        for item in config.keys {
            let trimmed = item.key.trim();
            // 配置 key 构建期 trim:认证侧对凭证值做 trim,配置侧带首尾空白
            // (如从 YAML 粘贴)会与所有请求凭证静默失配(fail-closed 401),
            // trim 后按规范化后的 key 建 map(与 BasicAuth username 同口径)。
            key_map.insert(trimmed.to_string(), item.client_id);
        }

        let raw_headers = config
            .header_names
            .unwrap_or_else(|| vec!["X-API-Key".to_string(), "api-key".to_string()]);
        let mut header_names = Vec::with_capacity(raw_headers.len());
        for h in raw_headers {
            header_names.push(parse_header_name(&h, "Header 名称")?);
        }

        let query_names = config
            .query_names
            .unwrap_or_else(|| vec!["api_key".to_string(), "apikey".to_string()]);

        let inject_client_header = config
            .inject_client_header
            .as_deref()
            .map(|h_name| parse_header_name(h_name, "注入 Header 名称"))
            .transpose()?;

        Ok(Self {
            key_map,
            header_names,
            query_names,
            inject_client_header,
            hide_credentials: config.hide_credentials,
        })
    }

    /// 提取并验证 API Key（支持多值 Header 与 URL Query Percent-Decoding）
    fn authenticate(&self, session: &Session) -> AuthResult<'_> {
        let headers = &session.req_header().headers;
        // 记录是否出现过「非空但未匹配」的凭证值:全部来源扫描完成后,
        // 有非匹配值 → InvalidKey,否则 → MissingKey。不能遇首个非匹配值
        // 即中止——多 Header 名/多值/Header+Query 并存时,合法客户端可能
        // 携带一个过期 key 与一个有效 key,中止会把合法请求误判 401。
        let mut saw_non_matching = false;

        // 1. 优先从 Header 检索匹配（使用 get_all 兼容多 Header 值场景）
        for hn in &self.header_names {
            for h_val in headers.get_all(hn) {
                if let Ok(val_str) = h_val.to_str() {
                    let val = val_str.trim();
                    if !val.is_empty() {
                        if let Some(client_id) = self.key_map.get(val) {
                            return AuthResult::Success {
                                client_id: client_id.as_str(),
                                source: ApiKeySource::Header(hn.clone()),
                            };
                        }
                        saw_non_matching = true;
                    }
                }
            }
        }

        // 2. 其次从 Query 参数检索匹配（包含 Percent-Decoding 还原）
        if let Some(query) = session.req_header().uri.query() {
            for q_name in &self.query_names {
                // 扫描该参数名的全部取值：仅取首个匹配值会在重复参数
                // (?api_key=stale&api_key=valid)时对合法客户端误判 401。
                for val in query_values(query, q_name, true) {
                    if let Some(client_id) = self.key_map.get(val.as_ref()) {
                        return AuthResult::Success {
                            client_id: client_id.as_str(),
                            source: ApiKeySource::Query,
                        };
                    }
                    saw_non_matching = true;
                }
            }
        }

        if saw_non_matching {
            AuthResult::InvalidKey
        } else {
            AuthResult::MissingKey
        }
    }
}

/// 从 query 串中剔除指定参数(凭证剥离用),返回剔除后的 query 串;
/// 无匹配参数时返回 None(调用方保持原 URI 零改动)。
///
/// **按原始字节剔除,不整体重编码**:form_urlencoded 解析+Serializer 重建
/// 会改变其余参数的字节(空格→+、编码往返),与同路由签名类插件的验签
/// 材料(客户端原始 query)不一致。仅按 '&' 切分、删除匹配 key 的 pair,
/// 其余字节原样保留。
///
/// key 比较与认证侧同口径(percent-decode 后比较):认证用 form_urlencoded
/// 解码,若剥离侧按原始字节比较,`?api%5Fkey=secret` 能通过认证但剥离
/// 不命中,凭证原样转发上游(安全边界分裂)。
impl GatewayPlugin for ApiKeyPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let (client_id, source) = match self.authenticate(session) {
                AuthResult::Success { client_id, source } => {
                    super::mark_custom_auth_credentials(ctx);
                    (client_id, source)
                }
                AuthResult::InvalidKey => {
                    // short_circuited 由 core 的 run_request_plugins 统一置位
                    return Ok(PluginAction::reject(401, "UNAUTHORIZED", "API Key 无效"));
                }
                AuthResult::MissingKey => {
                    // short_circuited 由 core 的 run_request_plugins 统一置位
                    return Ok(PluginAction::reject(401, "UNAUTHORIZED", "API Key 缺失"));
                }
            };

            // 若配置了剥离凭证,按来源剥离:Header 移除凭证头,Query 从 URI 中
            // 剔除凭证参数——query 凭证不剥离会原样转发上游并进入上游访问日志,
            // 与 header 剥离语义不一致(凭证泄露面)。
            if self.hide_credentials {
                match source {
                    ApiKeySource::Header(hn) => {
                        // 循环移除全部同名凭据头并同步 CaseMap，防止多值头残留泄漏给上游
                        super::remove_all_req_headers(session.req_header_mut(), &hn);
                    }
                    ApiKeySource::Query => {
                        strip_query_credentials(session, ctx, &self.query_names);
                    }
                }
            }

            // 若配置了注入下游 Header，清除客户端可能伪造的同名头，并注入 client_id
            if let Some(ref hn) = self.inject_client_header {
                super::inject_header_safely(session, hn, client_id, "ApiKey");
            }

            Ok(PluginAction::Continue)
        })())
    }
}

impl GatewayPluginWithConfig for ApiKeyPlugin {
    type Config = ApiKeyConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(ApiKeyPlugin, galax_plugin_schema::api_key::META);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::{rebuild_uri_with_query, strip_query_keys};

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
    fn test_query_value_percent_decoding() {
        let query = "api_key=hello%20world&foo=bar";
        let val = query_values(query, "api_key", true).next().unwrap();
        assert_eq!(val.as_ref(), "hello world");
    }

    /// query 取值必须 trim 空白，确保 `api_key= key ` 能与配置 key 精确匹配。
    #[test]
    fn test_query_value_trims_whitespace() {
        let query = "api_key=%20key%20&foo=bar";
        let val = query_values(query, "api_key", true).next().unwrap();
        assert_eq!(val.as_ref(), "key");
    }

    /// 回归:query 凭证剥离只剔除配置的凭证参数,保留其余参数,
    /// 且编码/解码往返无损。
    #[test]
    fn test_strip_query_params() {
        // 其余参数必须保留原始字节(不整体重编码——重编码会改变签名类
        // 插件的验签材料)
        assert_eq!(
            strip_query_keys("api_key=secret&foo=bar%20baz", &["api_key".to_string()]).as_deref(),
            Some("foo=bar%20baz")
        );
        // 无凭证参数:返回 None(调用方保持原 URI 零改动)
        assert_eq!(strip_query_keys("foo=bar", &["api_key".to_string()]), None);
        // 全部被剔除:返回空串(调用方重建 URI 时去掉 '?')
        assert_eq!(
            strip_query_keys("api_key=secret", &["api_key".to_string()]).as_deref(),
            Some("")
        );
        // 仅 key 匹配才剔除(值含 '=' 不误伤)
        assert_eq!(
            strip_query_keys("api_key=a=b&keep=1", &["api_key".to_string()]).as_deref(),
            Some("keep=1")
        );
        // 多凭证名:任一命中即剔除(ApiKey 支持多个 query 参数名)
        assert_eq!(
            strip_query_keys(
                "api_key=secret&apikey=also&keep=1",
                &["api_key".to_string(), "apikey".to_string()]
            )
            .as_deref(),
            Some("keep=1")
        );
        // percent-encoded 参数名与认证侧同口径解码后比较
        assert_eq!(
            strip_query_keys("to%6Ben=xxx&keep=1", &["token".to_string()]).as_deref(),
            Some("keep=1")
        );
    }

    /// 回归:query 凭证剥离后的 URI 重建保留 scheme/authority/path。
    #[test]
    fn test_rebuild_uri_with_query_keeps_authority() {
        let uri: http::Uri = "http://gw.example.com/pets?api_key=secret&status=ok"
            .parse()
            .unwrap();
        let rebuilt = rebuild_uri_with_query(&uri, "status=ok").unwrap();
        assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets?status=ok");
        // 空 query:去掉 '?'
        let rebuilt = rebuild_uri_with_query(&uri, "").unwrap();
        assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets");
    }
}
