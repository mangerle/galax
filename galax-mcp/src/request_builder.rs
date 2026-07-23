//! tools/call 参数到 HTTP 请求的转换器。
//!
//! 详见设计文档 §8.3、§9。按 tool 元信息的 [`params_mapping`](crate::tools::McpRouteMetaInfo::params_mapping)
//! 将 tools/call 的 `arguments` 严格装载到 path/query/header/body 对应位置,
//! 已消费参数不污染其他位置(避免 POST 参数同时出现在 query 与 body)。

use crate::McpCtx;
use crate::tools::{McpRouteMetaInfo, ParamLocation};
use bytes::Bytes;
use serde_json::Value;

/// tools/call 参数到 HTTP 请求的转换器。
pub struct RequestBuilder;

impl RequestBuilder {
    /// 根据 tool 元信息与 arguments,把 tools/call 转换为 HTTP 请求信息,写入 `mcp_ctx`。
    ///
    /// 按 `params_mapping` 装载:Path 替换模板、Query 拼 query、Header 存入 ctx、
    /// Body 组装为 JSON 请求体。每个参数仅在声明的位置出现一次,不跨位置污染。
    pub fn build(mcp_ctx: &mut McpCtx, tool: &McpRouteMetaInfo, arguments: &Value) {
        let mut path = tool.uri.clone();
        let mut query: Vec<String> = Vec::new();
        let mut headers: Vec<(String, String)> = tool.headers.clone();
        let mut body_map: serde_json::Map<String, Value> = serde_json::Map::new();

        for pm in &tool.params_mapping {
            let Some(val) = arguments.get(&pm.name) else {
                continue; // 缺参数跳过(required 校验由 dispatcher 在调用前完成)
            };
            match pm.location {
                ParamLocation::Path => {
                    // 值做百分号编码,防 / ? # 破坏路径或路径穿越
                    path = path.replace(
                        &format!("{{{}}}", pm.name),
                        &percent_encode(&value_to_str(val)),
                    );
                }
                ParamLocation::Query => {
                    query.push(format!(
                        "{}={}",
                        percent_encode(&pm.name),
                        percent_encode(&value_to_str(val))
                    ));
                }
                ParamLocation::Header => {
                    let v = value_to_str(val);
                    // 校验无 CR/LF,防 HTTP 请求头注入
                    if v.contains('\r') || v.contains('\n') {
                        log::warn!(
                            "MCP header 参数 [name={}] 包含非法回车换行符 (CR/LF)，已拒绝注入",
                            pm.name
                        );
                        continue;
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
                    body_map.insert(pm.name.clone(), val.clone());
                }
            }
        }

        // 请求体:POST/PUT/PATCH/DELETE 携带 Body 参数组装的 JSON,其余方法置空
        const METHODS_WITH_BODY: [&str; 4] = ["POST", "PUT", "PATCH", "DELETE"];
        if METHODS_WITH_BODY.contains(&tool.method.as_str()) {
            if body_map.is_empty() {
                mcp_ctx.rewritten_body = Some(Bytes::new());
                mcp_ctx.new_body_len = Some(0);
            } else {
                let body_value = if body_map.len() == 1 && body_map.contains_key("body") {
                    body_map.remove("body").unwrap_or_default()
                } else {
                    Value::Object(body_map)
                };
                match serde_json::to_vec(&body_value) {
                    Ok(body_bytes) => {
                        let bytes = Bytes::from(body_bytes);
                        mcp_ctx.new_body_len = Some(bytes.len());
                        mcp_ctx.rewritten_body = Some(bytes);
                        // 自动注入 Content-Type: application/json (若无) (§4.1)
                        if !headers
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                        {
                            headers
                                .push(("Content-Type".to_string(), "application/json".to_string()));
                        }
                    }
                    Err(e) => {
                        log::error!("序列化 MCP 请求体失败 [tool={}]: {e}", tool.tool_name);
                    }
                }
            }
        } else {
            mcp_ctx.rewritten_body = Some(Bytes::new());
            mcp_ctx.new_body_len = Some(0);
        }

        let uri = if query.is_empty() {
            path
        } else {
            format!("{}?{}", path, query.join("&"))
        };
        mcp_ctx.rewritten_method = Some(tool.method.clone());
        mcp_ctx.rewritten_uri = Some(uri);
        if !headers.is_empty() {
            mcp_ctx.rewritten_headers = Some(headers);
        }
    }
}

/// 标量 Value 转字符串(path/query/header 装载用);Object/Array 转 JSON 字符串。
fn value_to_str(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        _ => val.to_string(),
    }
}

/// RFC 3986 unreserved 字符集之外的字符做百分号编码。
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ParamLocation, ParamMapping, ToolInputSchema};
    use http::Method;

    fn meta(method: Method, uri: &str, mapping: Vec<ParamMapping>) -> McpRouteMetaInfo {
        McpRouteMetaInfo {
            tool_name: "t".to_string(),
            description: String::new(),
            input_schema: ToolInputSchema::default(),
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
        }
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
        RequestBuilder::build(&mut ctx, &tool, &args);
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
        RequestBuilder::build(&mut ctx, &tool, &args);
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
        RequestBuilder::build(&mut ctx, &tool, &args);
        let uri = ctx.rewritten_uri.as_deref().unwrap();
        assert!(uri.starts_with("/pets?"));
        assert!(uri.contains("status=available"));
        assert!(uri.contains("limit=10"));
    }

    #[test]
    fn raw_array_body_unwrapped() {
        let mut ctx = McpCtx::default();
        let tool = meta(Method::POST, "/tags", vec![pm("body", ParamLocation::Body)]);
        let args = serde_json::json!({ "body": ["tag1", "tag2"] });
        RequestBuilder::build(&mut ctx, &tool, &args);
        let body_bytes = ctx.rewritten_body.as_ref().unwrap();
        let body_json: serde_json::Value = serde_json::from_slice(body_bytes).unwrap();
        assert_eq!(body_json, serde_json::json!(["tag1", "tag2"]));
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
        RequestBuilder::build(&mut ctx, &tool, &args);
        let headers = ctx.rewritten_headers.as_ref().unwrap();
        assert_eq!(headers[0], ("X-Api-Key".to_string(), "secret".to_string()));
    }

    #[test]
    fn static_and_dynamic_headers_merged() {
        let mut ctx = McpCtx::default();
        let tool = McpRouteMetaInfo {
            tool_name: "t".to_string(),
            description: String::new(),
            input_schema: ToolInputSchema::default(),
            method: Method::GET,
            uri: "/pets".to_string(),
            params_mapping: vec![pm("X-Dynamic-Key", ParamLocation::Header)],
            headers: vec![
                ("X-Static-Key".to_string(), "static_val".to_string()),
                ("X-Dynamic-Key".to_string(), "default_val".to_string()),
            ],
        };
        let args = serde_json::json!({ "X-Dynamic-Key": "override_val" });
        RequestBuilder::build(&mut ctx, &tool, &args);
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
        RequestBuilder::build(&mut ctx, &tool, &args);
        assert_eq!(ctx.rewritten_uri.as_deref(), Some("/search?q=a%20b"));
    }
}
