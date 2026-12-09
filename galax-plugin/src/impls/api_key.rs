use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use http::HeaderValue;
use http::header::HeaderName;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use super::rebuild_uri_with_query;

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
    #[serde(default = "crate::impls::default_true")]
    pub hide_credentials: bool,
}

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
    fn validate_config_fields(config: &ApiKeyConfig) -> anyhow::Result<()> {
        if config.keys.is_empty() {
            anyhow::bail!("ApiKey 插件必须包含至少一条 key 配置");
        }
        for item in &config.keys {
            if item.key.trim().is_empty() {
                anyhow::bail!("ApiKey 配置中的 key 不能为空");
            }
        }
        if let Some(raw_headers) = &config.header_names {
            for h in raw_headers {
                HeaderName::from_str(h)
                    .map_err(|e| anyhow::anyhow!("无效的 Header 名称 [{}]: {}", h, e))?;
            }
        }
        if let Some(h_name) = &config.inject_client_header {
            HeaderName::from_str(h_name)
                .map_err(|e| anyhow::anyhow!("无效的注入 Header 名称 [{}]: {}", h_name, e))?;
        }
        Ok(())
    }

    pub fn new(config: ApiKeyConfig) -> anyhow::Result<Self> {
        Self::validate_config_fields(&config)?;

        let mut key_map = HashMap::with_capacity(config.keys.len());
        for item in config.keys {
            // 配置 key 构建期 trim:认证侧对凭证值做 trim,配置侧带首尾空白
            // (如从 YAML 粘贴)会与所有请求凭证静默失配(fail-closed 401),
            // trim 后按规范化后的 key 建 map(与 BasicAuth username 同口径)。
            key_map.insert(item.key.trim().to_string(), item.client_id);
        }

        let raw_headers = config
            .header_names
            .unwrap_or_else(|| vec!["X-API-Key".to_string(), "api-key".to_string()]);
        let mut header_names = Vec::with_capacity(raw_headers.len());
        for h in raw_headers {
            let hn = HeaderName::from_str(&h)
                .map_err(|e| anyhow::anyhow!("无效的 Header 名称 [{}]: {}", h, e))?;
            // 仅保留解析后的 HeaderName:原始字符串除构造期报错外不再使用
            // (旧实现把 (HeaderName, String) 成对存储,循环里 _raw_name 永不消费)
            header_names.push(hn);
        }

        let query_names = config
            .query_names
            .unwrap_or_else(|| vec!["api_key".to_string(), "apikey".to_string()]);

        let inject_client_header = if let Some(ref h_name) = config.inject_client_header {
            let hn = HeaderName::from_str(h_name)
                .map_err(|e| anyhow::anyhow!("无效的注入 Header 名称 [{}]: {}", h_name, e))?;
            Some(hn)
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
                // 扫描该参数名的**全部**取值:旧实现只取第一个匹配值,重复参数
                // (?api_key=stale&api_key=valid)时首个失效即误判 401,合法客户端
                // 或复写 query 参数的代理被拒绝(DoS,非绕过)。
                for val in query_values(query, q_name) {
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

/// 解析 URL Query 参数并执行 Percent-Decoding (URL 解码)。
/// 返回 trim 后的值:旧实现返回未 trim 的原始值,`api_key= key ` 永远
/// 无法匹配配置中的 `key`(合法客户端带空白被误判 401)。
///
/// 认证在热路径上,按值形态避免不必要的分配:
/// - 未编码值(form_urlencoded 产出 `Cow::Borrowed`)零分配借用;
/// - 已解码值(`Cow::Owned`)在无需 trim 时原样返回,需要 trim 时才重建。
///
/// 认证侧已改用 [`query_values`] 扫描全部同名取值;本函数仅保留供单测验证
/// 取值口径。
#[cfg(test)]
fn parse_query_value<'a>(query: &'a str, name: &str) -> Option<Cow<'a, str>> {
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == name {
            return match v {
                Cow::Borrowed(b) => {
                    let t = b.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(Cow::Borrowed(t))
                    }
                }
                Cow::Owned(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else if t.len() == s.len() {
                        Some(Cow::Owned(s))
                    } else {
                        Some(Cow::Owned(t.to_string()))
                    }
                }
            };
        }
    }
    None
}

/// 返回 query 串中指定参数名的**全部**非空取值(percent-decode + trim 后)。
/// 与 [`parse_query_value`] 的取值口径一致,但遍历所有同名参数而非只取首个:
/// 重复参数(`?api_key=stale&api_key=valid`)下,任一取值命中密钥即应放行。
fn query_values<'a>(query: &'a str, name: &'a str) -> impl Iterator<Item = Cow<'a, str>> + 'a {
    url::form_urlencoded::parse(query.as_bytes())
        .filter(move |(k, _)| k == name)
        .filter_map(|(_, v)| {
            // 先 match 再 trim:借用 Cow 内层(&'a str 或 owned),trim 结果的生命
            // 周期与迭代数据一致(与 parse_query_value 同结构;若先 trim 本地 v
            // 再 match,返回的借用会指向闭包内的临时值,编译不过)。
            match v {
                Cow::Borrowed(b) => {
                    let t = b.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(Cow::Borrowed(t))
                    }
                }
                Cow::Owned(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else if t.len() == s.len() {
                        // 无需 trim:原样返回 owned,避免重建
                        Some(Cow::Owned(s))
                    } else {
                        Some(Cow::Owned(t.to_string()))
                    }
                }
            }
        })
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
    fn name(&self) -> &str {
        "ApiKey"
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
                    ctx.has_auth_credentials = true;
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
                        // 走 pingora wrapper 同步 CaseMap,避免序列化断言 panic
                        let _ = session.req_header_mut().remove_header(&hn);
                    }
                    ApiKeySource::Query => {
                        let uri = session.req_header().uri.clone();
                        if let Some(query) = uri.query() {
                            // 快照剥离前的原始 query:同路由签名类插件(ApiSignature)
                            // 的验签材料是客户端实际发送的 query,剥离后当前值已
                            // 缺失凭证参数(见 PluginCtx::original_query)。
                            ctx.original_query.get_or_insert_with(|| query.to_string());
                            // 直接传 &self.query_names(String 切片),零堆分配——
                            // 旧实现每请求 collect 临时 Vec<&str>(见 strip_query_keys 注释)
                            if let Some(filtered) =
                                super::strip_query_keys(query, &self.query_names)
                            {
                                if let Some(new_uri) = rebuild_uri_with_query(&uri, &filtered) {
                                    session.req_header_mut().set_uri(new_uri);
                                }
                            }
                        }
                    }
                }
            }

            // 若配置了注入下游 Header，清除客户端可能伪造的同名头，并注入 client_id
            if let Some(ref hn) = self.inject_client_header {
                let req = session.req_header_mut();
                let _ = req.remove_header(hn);
                match HeaderValue::from_str(client_id) {
                    Ok(hv) => {
                        let _ = req.insert_header(hn.clone(), hv);
                    }
                    // 注入失败(client_id 含非法字符):上游拿不到消费者标识,
                    // 记 warn 而非静默跳过,否则排障时误以为上游未收转发数据。
                    Err(e) => {
                        log::warn!("ApiKey 注入 Client 头 [{}] 失败(值含非法字符): {:?}", hn, e)
                    }
                }
            }

            Ok(PluginAction::Continue)
        })())
    }
}

impl GatewayPluginWithConfig for ApiKeyPlugin {
    type Config = ApiKeyConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        Self::validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    ApiKeyPlugin,
    "ApiKey",
    "API Key 鉴权 (ApiKey)",
    "校验请求头或 Query 参数中的 API Key 凭证，通过 $O(1)$ 常数时间哈希比对，支持 Client ID 注入与凭证自动剥离。",
    "auth"
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::strip_query_keys;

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

    /// 回归:query 值带空白时返回 trim 后的值(旧实现返回未 trim 原始值,
    /// `api_key= key ` 永远无法匹配配置中的 `key`)。
    #[test]
    fn test_parse_query_value_trims_whitespace() {
        let query = "api_key=%20key%20&foo=bar";
        let val = parse_query_value(query, "api_key").unwrap();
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
