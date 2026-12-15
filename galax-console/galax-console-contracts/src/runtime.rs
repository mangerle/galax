//! 控制台运行时只读视图数据契约与查询抽象。

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;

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

/// 节点内部运行态接口路径与鉴权请求头常量。
pub mod paths {
    /// 节点内部运行态接口统一前缀。
    pub const PREFIX: &str = "/internal/runtime/";
    /// 系统信息快照。
    pub const SYSTEM_INFO: &str = "/internal/runtime/system-info";
    /// 运行指标快照。
    pub const METRICS: &str = "/internal/runtime/metrics";
    /// 服务名称列表。
    pub const SERVICE_NAMES: &str = "/internal/runtime/service-names";
    /// 服务实例与健康摘要。
    pub const SERVICES: &str = "/internal/runtime/services";
    /// 服务发现源生效 ID 列表。
    pub const DISCOVERY_ACTIVE: &str = "/internal/runtime/discovery-active";
    /// MCP 服务运行时状态摘要。
    pub const MCP_RUNTIME: &str = "/internal/runtime/mcp-runtime";
    /// MCP 服务工具明细（查询参数 `id`）。
    pub const MCP_TOOLS: &str = "/internal/runtime/mcp-tools";
    /// 节点内部接口与心跳共用的鉴权请求头。
    pub const NODE_TOKEN_HEADER: &str = "x-galax-node-token";
}

/// 运行态查询目标选择。
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum NodeSelector {
    /// 未显式指定节点：选择最近心跳的在线节点。
    #[default]
    Latest,
    /// 精确查询指定节点。
    Node(String),
    /// 聚合全部在线节点。
    Cluster,
}

impl NodeSelector {
    /// 从 HTTP 查询参数 `node_id` 解析目标：缺省/`auto` 为最近节点，`cluster` 为集群聚合。
    pub fn parse(node_id: Option<&str>) -> Self {
        match node_id.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("auto") => Self::Latest,
            Some("cluster") => Self::Cluster,
            Some(id) => Self::Node(id.to_string()),
        }
    }
}

/// 控制台运行时只读查询抽象。
#[async_trait]
pub trait RuntimeView: Send + Sync {
    async fn system_info(&self, selector: &NodeSelector) -> anyhow::Result<crate::SystemInfo>;
    async fn metrics(&self, selector: &NodeSelector) -> anyhow::Result<crate::SystemMetrics>;
    async fn service_names(&self, selector: &NodeSelector) -> anyhow::Result<Vec<ServiceNameItem>>;
    async fn services(
        &self,
        selector: &NodeSelector,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>>;
    async fn discovery_active_ids(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<HashSet<String>>;
    async fn mcp_runtime_statuses(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<McpRuntimeStatus>>;
    async fn mcp_tools(
        &self,
        selector: &NodeSelector,
        service_id: &str,
    ) -> anyhow::Result<serde_json::Value>;
}
