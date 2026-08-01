//! MCP 服务运行时实体与注册表(工具表 + 关联上游)。
//!
//! 由 `galax-core` 在构建 `GatewayState` 时,从 `McpServiceConfig` + OpenAPI 解析结果
//! 装配,随 `ArcSwap` 热更新。分发器与 `galax-core` 转发链通过本类型查询工具与上游。

use crate::openapi::ParsedToolPair;
use crate::tools::McpRouteMetaInfo;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 单个 MCP 服务的运行时实体:协议模型工具表 + 数据面元数据 HashMap 索引 + 关联上游服务名。
#[derive(Debug, Clone)]
pub struct McpServiceRuntime {
    /// 服务唯一标识(= `mcp_service.id`)。
    pub id: String,
    /// 是否启用。
    pub enabled: bool,
    /// tools/call 转发的上游服务名(对应 Galax 服务发现/LB 注册的服务名)。
    pub upstream: Option<String>,
    /// 暴露给 MCP tools/list 和控制台的协议模型列表。
    pub protocol_tools: Vec<Arc<rmcp::model::Tool>>,
    /// 内部 tools/call 转发使用的元数据索引表 (以净化后的 tool_name 为 key)。
    pub meta_map: HashMap<String, Arc<McpRouteMetaInfo>>,
}

impl McpServiceRuntime {
    /// 从解析得到的双重产物列表构造运行时实体。
    pub fn new(
        id: String,
        enabled: bool,
        upstream: Option<String>,
        pairs: Vec<ParsedToolPair>,
    ) -> Self {
        let mut protocol_tools = Vec::with_capacity(pairs.len());
        let mut meta_map = HashMap::with_capacity(pairs.len());

        for pair in pairs {
            let p_tool = Arc::new(pair.protocol_tool);
            let r_meta = Arc::new(pair.route_meta);
            protocol_tools.push(p_tool);
            meta_map.insert(r_meta.tool_name.clone(), r_meta);
        }

        Self {
            id,
            enabled,
            upstream,
            protocol_tools,
            meta_map,
        }
    }

    /// 更新/替换服务持有的工具集合。
    pub fn update_tools(&mut self, pairs: Vec<ParsedToolPair>) {
        let mut protocol_tools = Vec::with_capacity(pairs.len());
        let mut meta_map = HashMap::with_capacity(pairs.len());

        for pair in pairs {
            let p_tool = Arc::new(pair.protocol_tool);
            let r_meta = Arc::new(pair.route_meta);
            protocol_tools.push(p_tool);
            meta_map.insert(r_meta.tool_name.clone(), r_meta);
        }

        self.protocol_tools = protocol_tools;
        self.meta_map = meta_map;
    }

    /// 按工具名查找工具转发元信息 (O(1) 检索)。
    pub fn find_tool(&self, name: &str) -> Option<&Arc<McpRouteMetaInfo>> {
        self.meta_map.get(name)
    }

    /// 返回协议工具列表(用于 tools/list 响应)。
    pub fn list_tools(&self) -> &[Arc<rmcp::model::Tool>] {
        &self.protocol_tools
    }

    /// 返回服务持有的工具数量。
    pub fn tools_count(&self) -> usize {
        self.protocol_tools.len()
    }

    /// 返回工具元信息映射。
    pub fn meta_map(&self) -> &HashMap<String, Arc<McpRouteMetaInfo>> {
        &self.meta_map
    }
}

/// MCP 服务注册表:按服务名索引的运行时实体集合,支持聚合查询。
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

    pub fn services_map(&self) -> &HashMap<String, Arc<McpServiceRuntime>> {
        &self.services
    }

    /// 按服务名查找运行时实体。
    pub fn get(&self, id: &str) -> Option<&Arc<McpServiceRuntime>> {
        self.services.get(id)
    }

    /// 聚合所有已启用服务的工具(用于聚合入口 tools/list)。
    ///
    /// 返回 `(service_id, tool)` 序列。MCP 工具名全局唯一:多个服务因 id 前缀
    /// 冲突产生重名聚合工具时,保留**最长 id 前缀**服务的定义(id 降序、先出现者胜),
    /// 与 [`find_service_by_tool`] 的分发规则一致——否则客户端按 tools/list 展示的
    /// schema 传参,实际执行的是另一个工具。
    pub fn aggregate_tools(&self) -> Vec<(&str, &Arc<rmcp::model::Tool>)> {
        let mut seen = HashSet::new();
        let mut services: Vec<&Arc<McpServiceRuntime>> =
            self.services.values().filter(|s| s.enabled).collect();
        services.sort_by(|a, b| b.id.cmp(&a.id));
        services
            .into_iter()
            .flat_map(|s| s.protocol_tools.iter().map(move |t| (s.id.as_str(), t)))
            .filter(|(_, t)| seen.insert(t.name.clone()))
            .collect()
    }

    /// 聚合查找:按聚合工具名(形如 `{service_id}_{tool}`)反查所属服务与工具元信息。
    ///
    /// 多个服务 id 互为前缀时(服务 `a` 的工具 `b_c` 与服务 `a_b` 的工具 `c`
    /// 聚合名同为 `a_b_c`),**最长 id 前缀优先**,结果确定,消除 HashMap
    /// 迭代顺序导致的随机分发。
    pub fn find_service_by_tool(
        &self,
        full_name: &str,
    ) -> Option<(&Arc<McpServiceRuntime>, &Arc<McpRouteMetaInfo>)> {
        let mut best: Option<(usize, &Arc<McpServiceRuntime>, &Arc<McpRouteMetaInfo>)> = None;
        for s in self.services.values().filter(|s| s.enabled) {
            let prefix = format!("{}_", s.id);
            if let Some(tool_name) = full_name.strip_prefix(&prefix) {
                if let Some(tool) = s.find_tool(tool_name) {
                    let id_len = s.id.len();
                    if best.as_ref().map(|(l, _, _)| id_len > *l).unwrap_or(true) {
                        best = Some((id_len, s, tool));
                    }
                }
            }
        }
        best.map(|(_, s, t)| (s, t))
    }

    /// 是否没有任何 MCP 服务。
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}
