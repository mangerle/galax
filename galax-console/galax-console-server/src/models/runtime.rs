//! 控制台运行时只读视图的数据契约（兼容本地嵌入式实现与远程节点查询实现）。

use std::collections::HashMap;

use galax_model::{McpServiceConfig, ServiceConfig};
use serde::{Deserialize, Serialize};

/// 轻量服务名称条目（供路由与 MCP 表单下拉选择使用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceNameItem {
    pub name: String,
    pub service_type: String,
}

/// 服务实例展示数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceInstanceSummary {
    pub ip: String,
    pub port: u16,
    pub weight: u32,
    pub healthy: bool,
    pub protocol: String,
    pub metadata: HashMap<String, String>,
}

/// 服务聚合展示数据（通过 `#[serde(flatten)]` 复用 `ServiceConfig`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSummary {
    pub name: String,
    pub port: u16,
    pub namespace: String,
    pub service_type: String,
    pub endpoints: Vec<String>,
    pub instances: Vec<ServiceInstanceSummary>,
    #[serde(flatten)]
    pub config: ServiceConfig,
}

/// MCP 服务展示数据（配置 + 运行时健康摘要）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServiceSummary {
    #[serde(flatten)]
    pub config: McpServiceConfig,
    pub endpoint_path: String,
    pub tool_count: usize,
    pub healthy: bool,
    pub error_msg: Option<String>,
}

/// MCP 服务运行时加载状态（节点内部接口返回的最小状态集）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRuntimeStatus {
    pub service_id: String,
    pub tool_count: usize,
    pub enabled: bool,
}
