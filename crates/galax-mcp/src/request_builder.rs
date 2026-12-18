//! tools/call 参数到 HTTP 请求的转换器。
//!
//! 详见设计文档 §8.3、§9。按 tool 元信息的 [`params_mapping`](crate::tools::McpRouteMetaInfo::params_mapping)
//! 将 tools/call 的 `arguments` 严格装载到 path/query/header/body 对应位置,
//! 已消费参数不污染其他位置(避免 POST 参数同时出现在 query 与 body)。

use std::borrow::Cow;

use crate::McpCtx;
use crate::tools::{McpRouteMetaInfo, ParamLocation};
use bytes::Bytes;
use galax_model::url_util::percent_decode_preserving_plus;
use http::header::{HeaderName, HeaderValue};
use serde_json::Value;
use thiserror::Error;

/// 判断请求头名称是否属于禁止由 OpenAPI 参数覆盖的逐跳或传输控制头。
fn is_forbidden_upstream_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("content-length")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("upgrade")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
        || name.eq_ignore_ascii_case("proxy-connection")
}

/// MCP 工具参数构建请求时的领域错误。
#[derive(Debug, Error)]
pub enum RequestBuildError {
    /// 路径参数在解码后形成非法路径段，或为不合法的 Null/空值。
    #[error("MCP 路径参数 [{parameter}] 非法: {reason}")]
    InvalidPathParameter { parameter: String, reason: String },
    /// 请求头参数包含非法回车换行符或控制字符。
    #[error("MCP 请求头参数 [{parameter}] 非法: {reason}")]
    InvalidHeaderParameter { parameter: String, reason: String },
    /// JSON 请求体无法序列化。
    #[error("序列化 MCP 请求体失败 [tool={tool}]: {source}")]
    SerializeBody {
        tool: String,
        #[source]
        source: serde_json::Error,
    },
}

/// 单遍扫描将 URI 模板 `{param}` 替换为对应的已编码路径参数值，避免多次全串 `replace` 分配。
fn replace_path_placeholders(template: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() || !template.contains('{') {
        return template.to_string();
    }
    let extra: usize = params.iter().map(|(_, v)| v.len()).sum();
    let mut out = String::with_capacity(template.len() + extra);
    let mut rest = template;
    while let Some(open_idx) = rest.find('{') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];
        if let Some(close_idx) = after_open.find('}') {
            let key = &after_open[..close_idx];
            if let Some((_, val)) = params.iter().find(|(name, _)| *name == key) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &after_open[close_idx + 1..];
        } else {
            out.push('{');
            out.push_str(after_open);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// tools/call 参数到 HTTP 请求的转换器。
pub struct RequestBuilder;

impl RequestBuilder {
    /// 根据 tool 元信息与 arguments,把 tools/call 转换为 HTTP 请求信息,写入 `mcp_ctx`。
    ///
    /// 按 `params_mapping` 装载:Path 替换模板、Query 拼 query、Header 存入 ctx、
    /// Body 组装为 JSON 请求体。每个参数仅在声明的位置出现一次,不跨位置污染。
    ///
    /// # Errors
    /// 当路径/头参数不合法，或 JSON 请求体序列化失败时返回领域错误。
    pub fn build(
        mcp_ctx: &mut McpCtx,
        tool: &McpRouteMetaInfo,
        arguments: &Value,
    ) -> Result<(), RequestBuildError> {
        let mut path_params: Vec<(&str, String)> = Vec::new();
        let mut query = String::new();
        let mut headers: Vec<(String, String)> = tool.headers.clone();
        let mut body_fields: Vec<(&str, &Value)> = Vec::new();

        for pm in &tool.params_mapping {
            let Some(val) = arguments.get(&pm.name) else {
                continue; // 缺参数跳过(required 校验由 dispatcher 在调用前完成)
            };
            match pm.location {
                ParamLocation::Path => {
                    if val.is_null() {
                        return Err(RequestBuildError::InvalidPathParameter {
                            parameter: pm.name.clone(),
                            reason: "路径参数不得为 null".to_string(),
                        });
                    }
                    let value = value_to_cow(val);
                    validate_path_parameter(&pm.name, value.as_ref())?;
                    let mut encoded = String::with_capacity(value.len());
                    append_percent_encoded(&mut encoded, value.as_ref());
                    path_params.push((pm.name.as_str(), encoded));
                }
                ParamLocation::Query => {
                    if !query.is_empty() {
                        query.push('&');
                    }
                    append_percent_encoded(&mut query, &pm.name);
                    query.push('=');
                    append_percent_encoded(&mut query, value_to_cow(val).as_ref());
                }
                ParamLocation::Header => {
                    let v = value_to_cow(val).into_owned();
                    if is_forbidden_upstream_header(&pm.name) {
                        return Err(RequestBuildError::InvalidHeaderParameter {
                            parameter: pm.name.clone(),
                            reason: "禁止通过工具参数覆盖逐跳或传输控制请求头".to_string(),
                        });
                    }
                    if HeaderName::from_bytes(pm.name.as_bytes()).is_err() {
                        return Err(RequestBuildError::InvalidHeaderParameter {
                            parameter: pm.name.clone(),
                            reason: "请求头名称不符合 HTTP 规范".to_string(),
                        });
                    }
                    if HeaderValue::from_str(&v).is_err() {
                        return Err(RequestBuildError::InvalidHeaderParameter {
                            parameter: pm.name.clone(),
                            reason: "包含非法控制字符或回车换行符".to_string(),
                        });
                    }
                    if let Some(pos) = headers
                        .iter()
                        .position(|(k, _)| k.eq_ignore_ascii_case(&pm.name))
                    {
                        headers[pos].1 = v;
                    } else {
                        headers.push((pm.name.clone(), v));
                    }
                }
                ParamLocation::Body => {
                    body_fields.push((pm.name.as_str(), val));
                }
            }
        }
        let mut path = replace_path_placeholders(&tool.uri, &path_params);

        // 请求体:存在 Body 位参数即组装 JSON 请求体（借用流式序列化，零 Value 深拷贝）
        if body_fields.is_empty() {
            mcp_ctx.rewritten_body = Some(Bytes::new());
            mcp_ctx.new_body_len = Some(0);
        } else {
            let raw_body_val = tool
                .params_mapping
                .iter()
                .find(|pm| pm.location == ParamLocation::Body && pm.raw_body)
                .and_then(|pm| {
                    body_fields
                        .iter()
                        .find(|(k, _)| *k == pm.name.as_str())
                        .map(|(_, v)| *v)
                });
            let body_bytes = match raw_body_val {
                Some(v) => serde_json::to_vec(v),
                None => {
                    struct BorrowedJsonObject<'a>(&'a [(&'a str, &'a Value)]);
                    impl serde::Serialize for BorrowedJsonObject<'_> {
                        fn serialize<S: serde::Serializer>(
                            &self,
                            serializer: S,
                        ) -> Result<S::Ok, S::Error> {
                            use serde::ser::SerializeMap;
                            let mut map = serializer.serialize_map(Some(self.0.len()))?;
                            for (k, v) in self.0 {
                                map.serialize_entry(k, v)?;
                            }
                            map.end()
                        }
                    }
                    serde_json::to_vec(&BorrowedJsonObject(&body_fields))
                }
            }
            .map_err(|source| RequestBuildError::SerializeBody {
                tool: tool.tool_name.clone(),
                source,
            })?;
            let bytes = Bytes::from(body_bytes);
            mcp_ctx.new_body_len = Some(bytes.len());
            mcp_ctx.rewritten_body = Some(bytes);
            // 自动注入 Content-Type: application/json (若无) (§4.1)
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                headers.push(("Content-Type".to_string(), "application/json".to_string()));
            }
        }

        if !query.is_empty() {
            path.push(if path.contains('?') { '&' } else { '?' });
            path.push_str(&query);
        }
        mcp_ctx.rewritten_method = Some(tool.method.clone());
        mcp_ctx.rewritten_uri = Some(path);
        if !headers.is_empty() {
            mcp_ctx.rewritten_headers = Some(headers);
        }
        Ok(())
    }
}

/// 标量 Value 转字符串视图：String 直接借用，其余标量按需格式化；Object/Array 转 JSON 字符串。
fn value_to_cow(val: &Value) -> Cow<'_, str> {
    match val {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Number(n) => Cow::Owned(n.to_string()),
        Value::Bool(b) => Cow::Owned(b.to_string()),
        Value::Null => Cow::Borrowed(""),
        _ => Cow::Owned(val.to_string()),
    }
}

/// 校验 MCP 路径参数不会形成路径分隔或点段穿越。
fn validate_path_parameter(parameter: &str, raw_value: &str) -> Result<(), RequestBuildError> {
    // 仅包含百分号编码时才需要解码复核，普通参数零分配直接校验。
    let mut decoded = raw_value.contains('%').then(|| raw_value.to_string());
    if let Some(buffer) = decoded.as_mut() {
        // 覆盖常见的双重/三重编码输入，避免上游再次解码后形成 ../。
        for _ in 0..3 {
            let next = percent_decode_preserving_plus(buffer);
            if next == *buffer {
                break;
            }
            *buffer = next;
        }
    }
    let decoded = decoded.as_deref().unwrap_or(raw_value);

    let reason = if decoded == "." || decoded == ".." {
        Some("解码后不得为当前目录或上级目录段")
    } else if decoded.contains('/') || decoded.contains('\\') {
        Some("路径参数不得包含路径分隔符")
    } else if decoded.chars().any(char::is_control) {
        Some("路径参数不得包含控制字符")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(RequestBuildError::InvalidPathParameter {
            parameter: parameter.to_string(),
            reason: reason.to_string(),
        });
    }
    Ok(())
}

/// 百分号编码的 hex 大写字符表,按字节值索引(高 4 位 / 低 4 位各查一次)。
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// 将 RFC 3986 unreserved 字符集之外的字节百分号编码后追加到目标缓冲。
///
/// 通过一次统计需编码字节数精确预留容量，避免统一按 3 倍上界分配造成常规参数内存浪费，
/// 同时直接写入调用方缓冲，消除 query 拼接过程中的多个临时字符串分配。
fn append_percent_encoded(out: &mut String, input: &str) {
    let mut extra = 0usize;
    for b in input.bytes() {
        if !is_unreserved_byte(b) {
            extra = extra.saturating_add(2);
        }
    }
    out.reserve(input.len().saturating_add(extra));
    for b in input.bytes() {
        if is_unreserved_byte(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
}

/// 判断字节是否属于 RFC 3986 unreserved 字符集。
#[inline]
fn is_unreserved_byte(b: u8) -> bool {
    matches!(
        b,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ParamLocation, ParamMapping};
    use http::Method;

    fn meta(method: Method, uri: &str, mapping: Vec<ParamMapping>) -> McpRouteMetaInfo {
        McpRouteMetaInfo {
            tool_name: "t".to_string(),
            description: String::new(),
            method,
            uri: uri.to_string(),
            params_mapping: mapping,
            headers: vec![],
        }
    }

    fn pm(name: &str, loc: ParamLocation) -> ParamMapping {
        ParamMapping {
            name: name.to_string(),
            location: loc,
            required: false,
            raw_body: false,
        }
    }

    #[test]
    fn path_param_rejects_dot_segments_after_repeated_decoding() {
        let mapping = vec![pm("id", ParamLocation::Path)];
        let tool = meta(http::Method::GET, "/items/{id}", mapping);

        for value in ["..", "%2e%2e", "%252e%252e", ".%2e", "a/b", "a\\b"] {
            let mut ctx = McpCtx::default();
            let args = serde_json::json!({ "id": value });
            let error =
                RequestBuilder::build(&mut ctx, &tool, &args).expect_err("危险路径参数必须被拒绝");
            assert!(
                matches!(error, RequestBuildError::InvalidPathParameter { .. }),
                "路径参数 [{value}] 应返回 InvalidPathParameter，实际: {error:?}"
            );
        }
    }

    #[test]
    fn path_param_accepts_safe_segments() {
        let mapping = vec![pm("id", ParamLocation::Path)];
        let tool = meta(http::Method::GET, "/items/{id}", mapping);
        let mut ctx = McpCtx::default();
        let args = serde_json::json!({ "id": "order-123.v2" });

        RequestBuilder::build(&mut ctx, &tool, &args).expect("安全路径参数应可构建");
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/items/order-123.v2"));
    }

    #[test]
    fn path_param_replaced_no_query_pollution() {
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::GET,
            "/pet/{petId}",
            vec![pm("petId", ParamLocation::Path)],
        );
        let args = serde_json::json!({ "petId": 123 });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/pet/123"));
        assert_eq!(ctx.rewritten_method, Some(Method::GET));
        assert_eq!(ctx.new_body_len, Some(0));
    }

    #[test]
    fn post_body_not_polluted_by_path_or_query() {
        // 回归:POST /pet/{petId} + {petId,name,status},name/status 为 Body 位置,
        // 不得出现在 query,petId 不得混入 body。
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::POST,
            "/pet/{petId}",
            vec![
                pm("petId", ParamLocation::Path),
                pm("name", ParamLocation::Body),
                pm("status", ParamLocation::Body),
            ],
        );
        let args = serde_json::json!({ "petId": 123, "name": "Rex", "status": "available" });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/pet/123"));
        let body = ctx.rewritten_body.as_ref().unwrap();
        let parsed: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(parsed["name"], "Rex");
        assert_eq!(parsed["status"], "available");
        assert!(parsed.get("petId").is_none());
    }

    #[test]
    fn query_params_assembled() {
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::GET,
            "/pets",
            vec![
                pm("status", ParamLocation::Query),
                pm("limit", ParamLocation::Query),
            ],
        );
        let args = serde_json::json!({ "status": "available", "limit": 10 });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let uri = ctx.rewritten_uri.as_deref().unwrap();
        assert!(uri.starts_with("/pets?"));
        assert!(uri.contains("status=available"));
        assert!(uri.contains("limit=10"));
    }

    #[test]
    fn raw_array_body_unwrapped() {
        // 顶层 array requestBody:raw_body=true 时整体作为请求体(§3.20 解包)
        let mut ctx = McpCtx::default();
        let mut m = pm("body", ParamLocation::Body);
        m.raw_body = true;
        let tool = meta(Method::POST, "/tags", vec![m]);
        let args = serde_json::json!({ "body": ["tag1", "tag2"] });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let body_bytes = ctx.rewritten_body.as_ref().unwrap();
        let body_json: Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_json, serde_json::json!(["tag1", "tag2"]));
    }

    #[test]
    fn field_named_body_not_unwrapped() {
        // 真实字段名就叫 "body"(非 raw_body):必须按 {"body": ...} 组装,不再误解包
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::POST,
            "/widgets",
            vec![pm("body", ParamLocation::Body)],
        );
        let args = serde_json::json!({ "body": { "size": 10 } });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let body_bytes = ctx.rewritten_body.as_ref().unwrap();
        let body_json: Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_json, serde_json::json!({ "body": { "size": 10 } }));
    }

    #[test]
    fn get_with_body_params_keeps_body() {
        // GET 带 Body 位参数(Elasticsearch 风格):不再静默丢弃请求体
        let mut ctx = McpCtx::default();
        let tool = meta(Method::GET, "/search", vec![pm("q", ParamLocation::Body)]);
        let args = serde_json::json!({ "q": "elastic" });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let body_bytes = ctx.rewritten_body.as_ref().unwrap();
        let body_json: Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_json, serde_json::json!({ "q": "elastic" }));
    }

    #[test]
    fn header_params_stored() {
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::GET,
            "/pets",
            vec![pm("X-Api-Key", ParamLocation::Header)],
        );
        let args = serde_json::json!({ "X-Api-Key": "secret" });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let headers = ctx.rewritten_headers.as_ref().unwrap();
        assert_eq!(headers[0], ("X-Api-Key".to_string(), "secret".to_string()));
    }

    #[test]
    fn static_and_dynamic_headers_merged() {
        let mut ctx = McpCtx::default();
        let tool = McpRouteMetaInfo {
            tool_name: "t".to_string(),
            description: String::new(),
            method: Method::GET,
            uri: "/pets".to_string(),
            params_mapping: vec![pm("X-Dynamic-Key", ParamLocation::Header)],
            headers: vec![
                ("X-Static-Key".to_string(), "static_val".to_string()),
                ("X-Dynamic-Key".to_string(), "default_val".to_string()),
            ],
        };
        let args = serde_json::json!({ "X-Dynamic-Key": "override_val" });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        let headers = ctx.rewritten_headers.as_ref().unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(
            headers[0],
            ("X-Static-Key".to_string(), "static_val".to_string())
        );
        assert_eq!(
            headers[1],
            ("X-Dynamic-Key".to_string(), "override_val".to_string())
        );
    }

    #[test]
    fn query_value_percent_encoded() {
        let mut ctx = McpCtx::default();
        let tool = meta(Method::GET, "/search", vec![pm("q", ParamLocation::Query)]);
        let args = serde_json::json!({ "q": "a b" });
        RequestBuilder::build(&mut ctx, &tool, &args).unwrap();
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/search?q=a%20b"));
    }

    #[test]
    fn existing_query_uses_ampersand_and_rejects_null_path_or_crlf_header() {
        let mut ctx = McpCtx::default();
        let tool = meta(
            Method::GET,
            "/search?v=2",
            vec![pm("q", ParamLocation::Query)],
        );
        RequestBuilder::build(&mut ctx, &tool, &serde_json::json!({ "q": "rust" })).unwrap();
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/search?v=2&q=rust"));

        let path_tool = meta(
            Method::GET,
            "/items/{id}",
            vec![pm("id", ParamLocation::Path)],
        );
        assert!(matches!(
            RequestBuilder::build(&mut ctx, &path_tool, &serde_json::json!({ "id": null })),
            Err(RequestBuildError::InvalidPathParameter { .. })
        ));

        let hdr_tool = meta(
            Method::GET,
            "/items",
            vec![pm("Authorization", ParamLocation::Header)],
        );
        assert!(matches!(
            RequestBuilder::build(
                &mut ctx,
                &hdr_tool,
                &serde_json::json!({ "Authorization": "Bearer x\r\nEvil: 1" })
            ),
            Err(RequestBuildError::InvalidHeaderParameter { .. })
        ));
    }
}
