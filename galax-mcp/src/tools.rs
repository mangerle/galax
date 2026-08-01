//! MCP 工具定义与工具元信息(驱动 tools/call 的 HTTP 转发)。

use http::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// MCP 工具的输入参数 JSON Schema。
///
/// 简化为 `object` 类型 + `properties` + `required`,足以表达 OpenAPI 参数契约。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInputSchema {
    /// schema 类型,固定为 "object"。
    #[serde(rename = "type")]
    pub schema_type: String,
    /// 每个参数的属性定义。
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub properties: Map<String, Value>,
    /// 必填参数名列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
}

impl Default for ToolInputSchema {
    fn default() -> Self {
        Self {
            schema_type: "object".to_string(),
            properties: Map::new(),
            required: Vec::new(),
        }
    }
}

/// 参数到 HTTP 请求的位置映射。详见设计文档 §8.3。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamLocation {
    /// 路径模板占位符 `{param}`。
    Path,
    /// URL 查询参数。
    Query,
    /// 请求头。
    Header,
    /// 请求体字段。
    Body,
}

/// 单个参数的映射信息:参数名 + 装载位置 + 是否必填。
#[derive(Debug, Clone)]
pub struct ParamMapping {
    pub name: String,
    pub location: ParamLocation,
    pub required: bool,
    /// 是否为「原始请求体」参数(OpenAPI 参数声明 `x-gateway-raw-body: true`)。
    /// 为 true 时该参数的值整体作为请求体(数组/对象/原始 JSON),
    /// 不再包一层 `{"body": ...}`;普通名为 "body" 的字段不受影响。
    pub raw_body: bool,
}

/// MCP 工具元信息,驱动 tools/call 的 HTTP 转换。
///
/// 由 [`crate::openapi::parse_openapi`] 从 OpenAPI 规范生成,与 MCP `Tool` 一一对应
/// (同名,工具名即 OpenAPI operationId)。转发时由 [`crate::request_builder::RequestBuilder`]
/// 消费:按 [`params_mapping`](Self::params_mapping) 将 tools/call 的 `arguments` 严格
/// 装载到 path/query/header/body 对应位置,避免参数跨位置污染(设计文档 §8.3)。
#[derive(Debug, Clone)]
pub struct McpRouteMetaInfo {
    /// MCP 工具名(= OpenAPI operationId,缺失时由 path+method 生成)。
    pub tool_name: String,
    /// 工具描述(summary + description)。
    pub description: String,
    /// MCP 工具入参契约。
    pub input_schema: ToolInputSchema,
    /// 映射的 HTTP 方法。
    pub method: Method,
    /// 映射的 HTTP 路径模板(含 `{param}` 占位符)。
    pub uri: String,
    /// 参数位置映射(path/query/header/body),驱动 RequestBuilder 按位置装载。
    pub params_mapping: Vec<ParamMapping>,
    /// 额外附加的请求头(静态,非 arguments 来源)。
    pub headers: Vec<(String, String)>,
}
