//! MCP 服务运行时实体与注册表(工具表 + 关联上游)。
//!
//! 由 `galax-core` 在构建 `GatewayState` 时,从 `McpServiceConfig` + OpenAPI 解析结果
//! 装配,随 `ArcSwap` 热更新。分发器与 `galax-core` 转发链通过本类型查询工具与上游。

use crate::tools::McpRouteMetaInfo;
use std::collections::HashMap;
use std::sync::Arc;

/// 单个 MCP 服务的运行时实体:工具表 + 关联上游服务名。
#[derive(Debug, Clone)]
pub struct McpServiceRuntime {
    /// 服务唯一标识(= `mcp_service.id`)。
    pub id: String,
    /// 是否启用。
    pub enabled: bool,
    /// tools/call 转发的上游服务名(对应 Galax 服务发现/LB 注册的服务名)。
    pub upstream: Option<String>,
    /// 从 OpenAPI 生成的工具表。
    pub tools: Vec<Arc<McpRouteMetaInfo>>,
}

impl McpServiceRuntime {
    /// 按工具名查找工具元信息。
    pub fn find_tool(&self, name: &str) -> Option<&Arc<McpRouteMetaInfo>> {
        self.tools.iter().find(|t| t.tool_name == name)
    }

    /// 返回工具列表(用于 tools/list 响应)。
    pub fn list_tools(&self) -> &[Arc<McpRouteMetaInfo>] {
        &self.tools
    }
}

/// MCP 服务注册表:按服务名索引的运行时实体集合,支持聚合查询。
///
/// 聚合入口(`/mcp-servers`)将所有已启用服务的工具合并暴露,tools/call 时
/// 按工具名反查所属服务,自动分发到对应后端(详见设计文档 §5.2)。
#[derive(Debug, Default, Clone)]
pub struct McpRegistry {
    services: HashMap<String, Arc<McpServiceRuntime>>,
}

impl McpRegistry {
    pub fn new(services: Vec<Arc<McpServiceRuntime>>) -> Self {
        let map = services.into_iter().map(|s| (s.id.clone(), s)).collect();
        Self { services: map }
    }

    pub fn new_from_map(services: HashMap<String, Arc<McpServiceRuntime>>) -> Self {
        Self { services }
    }

    pub fn get_services_map(&self) -> &HashMap<String, Arc<McpServiceRuntime>> {
        &self.services
    }

    /// 按服务名查找运行时实体。
    pub fn get(&self, id: &str) -> Option<&Arc<McpServiceRuntime>> {
        self.services.get(id)
    }

    /// 聚合所有已启用服务的工具(用于聚合入口 tools/list)。
    ///
    /// 返回 `(service_id, tool)` 序列,供调用方在 tools/call 时反查所属服务。
    pub fn aggregate_tools(&self) -> Vec<(&str, &Arc<McpRouteMetaInfo>)> {
        self.services
            .values()
            .filter(|s| s.enabled)
            .flat_map(|s| s.tools.iter().map(move |t| (s.id.as_str(), t)))
            .collect()
    }

    /// 聚合查找:按聚合工具名(形如 `{service_id}_{tool}`)反查所属服务与工具。
    ///
    /// 用于聚合入口 tools/call 分发:聚合 tools/list 的工具名带 service_id 前缀,
    /// 此处按前缀解析到对应服务,再定位工具,避免跨服务同名工具冲突。详见设计文档 §5.2。
    pub fn find_service_by_tool(
        &self,
        full_name: &str,
    ) -> Option<(&Arc<McpServiceRuntime>, &Arc<McpRouteMetaInfo>)> {
        for s in self.services.values().filter(|s| s.enabled) {
            let prefix = format!("{}_", s.id);
            if let Some(tool_name) = full_name.strip_prefix(&prefix) {
                if let Some(tool) = s.find_tool(tool_name) {
                    return Some((s, tool));
                }
            }
        }
        None
    }

    /// 是否没有任何 MCP 服务。
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}
