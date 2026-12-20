//! JSON-RPC 2.0 消息模型,服务于 MCP 协议的请求/响应/错误表达。
//!
//! MCP 以 JSON-RPC 2.0 作为消息信封,本模块提供请求、成功响应、错误响应三类模型,
//! 以及请求标识与标准错误码。模型刻意保持精简,未覆盖的 MCP 扩展字段一律以
//! `serde_json::Value` 透传,避免引入庞杂的强类型层。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC 协议版本字符串。
pub const JSONRPC_VERSION: &str = "2.0";

/// MCP 协议版本(2024-11-05 SSE 规范)。
pub const LATEST_PROTOCOL_VERSION: &str = "2024-11-05";

/// JSON-RPC 标准错误码。
pub mod error_code {
    /// 解析错误:服务端接收到无法解析的 JSON。
    pub const PARSE_ERROR: i32 = -32700;
    /// 非法请求:发送的 JSON 不是合法的 JSON-RPC 请求。
    pub const INVALID_REQUEST: i32 = -32600;
    /// 方法未找到:该方法不存在或不可用。
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// 非法参数:方法参数无效。
    pub const INVALID_PARAMS: i32 = -32602;
    /// 内部错误:方法执行过程中发生内部错误。
    pub const INTERNAL_ERROR: i32 = -32603;
    /// 权限不足:调用方无权执行目标 MCP 工具（JSON-RPC 保留服务端错误区间）。
    pub const FORBIDDEN: i32 = -32003;
    /// 触发限流:目标 MCP 工具调用超过配额上限（JSON-RPC 保留服务端错误区间）。
    pub const RATE_LIMITED: i32 = -32029;
}

/// JSON-RPC 请求标识,可为整数（含 JSON 浮点形式整数如 `1.0`）或字符串。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum RequestId {
    Integer(i64),
    String(String),
}

impl<'de> Deserialize<'de> for RequestId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RequestIdVisitor;

        impl<'de> serde::de::Visitor<'de> for RequestIdVisitor {
            type Value = RequestId;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("整数、整数值的浮点数或字符串")
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<RequestId, E> {
                Ok(RequestId::Integer(v))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<RequestId, E> {
                i64::try_from(v)
                    .map(RequestId::Integer)
                    .map_err(|_| E::custom("请求 id 超出 i64 范围"))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<RequestId, E> {
                // 对齐 rmcp 3.6 修复：JSON 中如 `1.0` 形式表示的整数 id 应接受为 Integer
                if v.is_finite()
                    && v.fract() == 0.0
                    && v >= (i64::MIN as f64)
                    && v < (i64::MAX as f64)
                {
                    Ok(RequestId::Integer(v as i64))
                } else {
                    Err(E::custom("浮点请求 id 必须为有限且无小数部分的整数"))
                }
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<RequestId, E> {
                Ok(RequestId::String(v.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<RequestId, E> {
                Ok(RequestId::String(v))
            }
        }

        deserializer.deserialize_any(RequestIdVisitor)
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestId::Integer(n) => write!(f, "{n}"),
            RequestId::String(s) => write!(f, "{s}"),
        }
    }
}

/// JSON-RPC 2.0 请求。
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// id 字段是否**显式出现**(含 null)。通知的判定依据是字段缺席,
    /// 而 `"id": null` 是合法的请求 id,必须收到回显 `"id": null` 的响应
    /// (JSON-RPC 2.0 §4.2/§5);旧的 `id.is_none()` 判定把两者混为一谈。
    #[serde(skip)]
    pub has_id: bool,
}

impl<'de> Deserialize<'de> for JsonRpcRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // 手写 Map visitor 精确感知 id 字段是否**出现**:serde 的 Option<Value>
        // 会把显式 null 与字段缺席都解析成 None,任何嵌套 Option 组合都无法
        // 区分两者(已实证);而通知与 null-id 请求的判定恰恰依赖这一区别。
        struct RequestVisitor;

        impl<'de> serde::de::Visitor<'de> for RequestVisitor {
            type Value = JsonRpcRequest;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("一个 JSON-RPC 2.0 请求对象")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                enum Field {
                    Jsonrpc,
                    Id,
                    Method,
                    Params,
                    Ignore,
                }

                struct FieldVisitor;
                impl<'de> serde::de::Visitor<'de> for FieldVisitor {
                    type Value = Field;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("JSON-RPC 请求字段名")
                    }

                    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Field, E> {
                        Ok(match v {
                            "jsonrpc" => Field::Jsonrpc,
                            "id" => Field::Id,
                            "method" => Field::Method,
                            "params" => Field::Params,
                            _ => Field::Ignore,
                        })
                    }
                }

                struct FieldSeed;
                impl<'de> serde::de::DeserializeSeed<'de> for FieldSeed {
                    type Value = Field;

                    fn deserialize<D: serde::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> Result<Field, D::Error> {
                        deserializer.deserialize_identifier(FieldVisitor)
                    }
                }

                let mut jsonrpc: Option<String> = None;
                let mut id: Option<RequestId> = None;
                let mut id_present = false;
                let mut method: Option<String> = None;
                let mut params: Option<Value> = None;
                while let Some(field) = map.next_key_seed(FieldSeed)? {
                    match field {
                        Field::Jsonrpc => jsonrpc = Some(map.next_value()?),
                        Field::Id => {
                            id_present = true;
                            id = map.next_value().map_err(|e| {
                                // 非法 id 类型(对象/数组/bool 等)构成 Invalid Request:
                                // 规范 §4.2.3 要求返回 -32600 错误(id 为 null),不能
                                // 静默回落 null 后按正常请求处理。
                                serde::de::Error::custom(format!("id 类型不合法: {e}"))
                            })?;
                        }
                        Field::Method => method = Some(map.next_value()?),
                        Field::Params => params = Some(map.next_value()?),
                        Field::Ignore => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(JsonRpcRequest {
                    jsonrpc: jsonrpc.ok_or_else(|| serde::de::Error::missing_field("jsonrpc"))?,
                    id,
                    method: method.ok_or_else(|| serde::de::Error::missing_field("method"))?,
                    params,
                    has_id: id_present,
                })
            }
        }

        deserializer.deserialize_map(RequestVisitor)
    }
}

/// JSON-RPC 2.0 成功响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    /// 恒序列化(含 null):响应只产生于非通知请求,`"id": null` 请求的
    /// 响应必须回显 `"id": null`;错误响应在 id 无法识别时同样必须为 null。
    pub id: Option<RequestId>,
    pub result: Value,
}

impl JsonRpcResponse {
    pub fn new(id: Option<RequestId>, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result,
        }
    }
}

/// 零中间 `serde_json::Value` AST 树的借用 JSON-RPC 2.0 成功响应信封。
///
/// 在 `tools/call` 上游大响应直出路径中，直接流式序列化 `result: &T`，
/// 避免先 `serde_json::to_value` 再 `serde_json::to_vec` 造成 2 倍以上内存与 CPU 放大。
#[derive(Debug, Serialize)]
pub struct JsonRpcResponseRef<'a, T: Serialize> {
    pub jsonrpc: &'static str,
    pub id: Option<&'a RequestId>,
    pub result: &'a T,
}

impl<'a, T: Serialize> JsonRpcResponseRef<'a, T> {
    #[inline]
    pub fn new(id: Option<&'a RequestId>, result: &'a T) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result,
        }
    }
}

/// JSON-RPC 2.0 错误响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub jsonrpc: String,
    /// 恒序列化(含 null):语义同 [`JsonRpcResponse::id`]。
    pub id: Option<RequestId>,
    pub error: JsonRpcErrorDetail,
}

/// JSON-RPC 错误详情。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcErrorDetail {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn new(id: Option<RequestId>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            error: JsonRpcErrorDetail {
                code,
                message: message.into(),
                data: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归:显式 "id": null 是合法的请求 id(非通知),必须能解析且 has_id=true;
    /// 通知的判定依据是 id 字段**缺席**。
    #[test]
    fn test_explicit_null_id_is_not_notification() {
        let req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#).unwrap();
        assert!(req.has_id, "显式 id:null 必须标记 has_id(不是通知)");
        assert_eq!(req.id, None);

        let req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"ping"}"#).unwrap();
        assert!(!req.has_id, "缺席 id 字段才是通知");
    }

    /// 回归:null-id 请求的响应必须回显 "id": null(不能省略该字段)。
    #[test]
    fn test_null_id_response_serializes_id_null() {
        let resp = JsonRpcResponse::new(None, serde_json::json!({}));
        let s = serde_json::to_string(&resp).unwrap();
        assert!(
            s.contains("\"id\":null"),
            "null-id 请求的响应必须回显 id:null,实际: {s}"
        );

        let err = JsonRpcError::new(None, error_code::INVALID_REQUEST, "bad");
        let s = serde_json::to_string(&err).unwrap();
        assert!(
            s.contains("\"id\":null"),
            "错误响应同样必须回显 id:null,实际: {s}"
        );
    }

    /// 普通请求 id 正常解析与回显。
    #[test]
    fn test_integer_and_string_ids() {
        let req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#).unwrap();
        assert_eq!(req.id, Some(RequestId::Integer(42)));
        assert!(req.has_id);

        let req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#).unwrap();
        assert_eq!(req.id, Some(RequestId::String("abc".to_string())));
    }

    /// 回归:非法类型的 id(对象/数组/bool)构成 Invalid Request,
    /// 反序列化必须失败(而非静默回落 null 后按正常请求处理)。
    #[test]
    fn test_invalid_id_type_rejected() {
        for bad in [r#"{"a":1}"#, "[1,2]", "true", "1.5"] {
            let json = format!(r#"{{"jsonrpc":"2.0","id":{bad},"method":"ping"}}"#);
            assert!(
                serde_json::from_str::<JsonRpcRequest>(&json).is_err(),
                "非法 id 类型 {bad} 必须使请求解析失败(Invalid Request)"
            );
        }

        let float_int: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":7.0,"method":"ping"}"#).unwrap();
        assert_eq!(float_int.id, Some(RequestId::Integer(7)));
    }
}
