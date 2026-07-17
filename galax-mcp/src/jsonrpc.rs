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
}

/// JSON-RPC 请求标识,可为整数或字符串。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum RequestId {
    Integer(i64),
    String(String),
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 成功响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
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

/// JSON-RPC 2.0 错误响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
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
