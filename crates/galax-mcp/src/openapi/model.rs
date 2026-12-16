use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// OpenAPI 规范的解析视图(仅提取生成 MCP 工具所需的字段)。
#[derive(Debug, Deserialize)]
pub(crate) struct OpenApiSpec {
    pub openapi: Option<String>,
    pub swagger: Option<String>,
    pub paths: BTreeMap<String, PathItem>,
    pub components: Option<Components>,
    /// Swagger 2.0 的 schema 定义(`#/definitions/` 引用目标)。
    #[serde(default)]
    pub definitions: Option<HashMap<String, Value>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Components {
    #[serde(default)]
    pub schemas: HashMap<String, Value>,
    /// OpenAPI 3 可复用的参数定义(`#/components/parameters/` 引用目标)。
    #[serde(default)]
    pub parameters: HashMap<String, Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PathItem {
    pub get: Option<Operation>,
    pub post: Option<Operation>,
    pub put: Option<Operation>,
    pub delete: Option<Operation>,
    pub patch: Option<Operation>,
    pub head: Option<Operation>,
    pub options: Option<Operation>,
    pub trace: Option<Operation>,
    #[serde(default)]
    pub parameters: Option<Vec<Parameter>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Operation {
    #[serde(rename = "operationId")]
    pub operation_id: Option<String>,
    pub summary: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: Option<Vec<Parameter>>,
    #[serde(rename = "requestBody")]
    pub request_body: Option<RequestBody>,
    /// OpenAPI 2.0 / 3.x 响应定义表（用于推导工具 `outputSchema`）。
    #[serde(default)]
    pub responses: BTreeMap<String, ResponseSpec>,
}

/// OpenAPI 响应条目（兼容 OAS 3.x `content` 与 Swagger 2.0 `schema`）。
#[derive(Debug, Deserialize, Default)]
pub(crate) struct ResponseSpec {
    #[serde(default)]
    pub content: Option<HashMap<String, MediaType>>,
    #[serde(default)]
    pub schema: Option<Value>,
}

#[derive(Debug, Deserialize, Clone)]
pub(crate) struct Parameter {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "in", default)]
    pub in_location: Option<String>,
    #[serde(rename = "$ref")]
    pub ref_path: Option<String>,
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub schema: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RequestBody {
    #[serde(default)]
    pub content: Option<HashMap<String, MediaType>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MediaType {
    pub schema: Option<Value>,
}
