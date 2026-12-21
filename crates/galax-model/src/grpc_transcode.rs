//! HTTP/JSON ↔ gRPC 自动转码服务配置模型（同时支持 Unary 一元 RPC 与 Server Streaming 转 SSE）。

use serde::{Deserialize, Serialize};

/// Protobuf `FileDescriptorSet`（`.pb`）来源。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProtoDescriptorSource {
    /// 从本地磁盘读取 `protoc --include_imports --descriptor_set_out=...` 生成的 `.pb` 文件。
    File { path: String },
    /// 直接内联 Base64 编码的 `FileDescriptorSet` 二进制内容（便于配置中心/MySQL/etcd 分发）。
    InlineBase64 { content: String },
}

/// 可选的手工 HTTP 映射规则（用于为未声明 `google.api.http` 注解的旧 proto 补充 REST 绑定）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GrpcHttpBindingOverride {
    /// 全限定 RPC 方法名，例如 `"orders.v1.OrderService/GetOrder"`。
    pub full_method: String,
    /// HTTP 方法（`GET` / `POST` / `PUT` / `DELETE` / `PATCH`）。
    pub http_method: String,
    /// REST 路径模板，例如 `"/v1/orders/{id}"` 或 `"/v1/orders/{order.id}"`。
    pub path: String,
    /// 请求体映射规则：`None` 表示不读 Body，`Some("*")` 表示根对象，`Some("field")` 表示嵌套到指定字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// 响应体裁剪字段名（为空返回完整响应消息 JSON）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
}

/// 单组 HTTP/JSON ↔ gRPC 自动转码服务配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GrpcTranscodeServiceConfig {
    /// 转码服务唯一标识。
    pub id: String,
    /// 是否启用（默认 `true`）。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 上游目标地址（支持 `lb://service`、`http://host:port` 或 `https://host:port`，自动以 HTTP/2 转发）。
    pub upstream: String,
    /// Protobuf `FileDescriptorSet` 来源。
    pub descriptor: ProtoDescriptorSource,
    /// 可选服务名白名单（如 `["orders.v1.OrderService"]`）；为空时暴露描述符内全部带 HTTP 绑定的服务。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// 可选的手工 HTTP 映射覆盖/补充规则。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_bindings: Vec<GrpcHttpBindingOverride>,
    /// 单笔 HTTP 请求体最大允许字节数（默认 4 MiB）。
    #[serde(default = "default_max_request_body_bytes")]
    pub max_request_body_bytes: usize,
    /// 单个 gRPC 响应帧最大允许字节数（默认 16 MiB）。
    #[serde(default = "default_max_response_frame_bytes")]
    pub max_response_frame_bytes: usize,
}

fn default_true() -> bool {
    true
}

fn default_max_request_body_bytes() -> usize {
    4 * 1024 * 1024
}

fn default_max_response_frame_bytes() -> usize {
    16 * 1024 * 1024
}
