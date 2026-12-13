//! MCP 服务运行时实体与注册表(工具表 + 关联上游)。
//!
//! 由 `galax-core` 在构建 `GatewayState` 时,从 `McpServiceConfig` + OpenAPI 解析结果
//! 装配,随 `ArcSwap` 热更新。分发器与 `galax-core` 转发链通过本类型查询工具与上游。

use crate::openapi::ParsedToolPair;
use crate::tools::McpRouteMetaInfo;
use rmcp::model::Tool;
use serde_json::Value;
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
    /// 构建期序列化的 tools/list 单项，避免每次分页请求重复序列化。
    tool_values: Arc<[Value]>,
}

struct CompiledToolParts {
    protocol_tools: Vec<Arc<Tool>>,
    meta_map: HashMap<String, Arc<McpRouteMetaInfo>>,
    tool_values: Arc<[Value]>,
}

impl McpServiceRuntime {
    fn compile_tool_parts(pairs: Vec<ParsedToolPair>) -> CompiledToolParts {
        let mut protocol_tools = Vec::with_capacity(pairs.len());
        let mut meta_map = HashMap::with_capacity(pairs.len());
        let mut tool_values = Vec::with_capacity(pairs.len());

        for pair in pairs {
            let p_tool = Arc::new(pair.protocol_tool);
            let r_meta = Arc::new(pair.route_meta);
            tool_values.push(serialize_tool_value(p_tool.as_ref()));
            protocol_tools.push(p_tool);
            meta_map.insert(r_meta.tool_name.clone(), r_meta);
        }

        CompiledToolParts {
            protocol_tools,
            meta_map,
            tool_values: tool_values.into(),
        }
    }

    /// 从解析得到的双重产物列表构造运行时实体。
    pub fn new(
        id: String,
        enabled: bool,
        upstream: Option<String>,
        pairs: Vec<ParsedToolPair>,
    ) -> Self {
        let parts = Self::compile_tool_parts(pairs);
        Self {
            id,
            enabled,
            upstream,
            protocol_tools: parts.protocol_tools,
            meta_map: parts.meta_map,
            tool_values: parts.tool_values,
        }
    }

    /// 更新/替换服务持有的工具集合。
    pub fn update_tools(&mut self, pairs: Vec<ParsedToolPair>) {
        let parts = Self::compile_tool_parts(pairs);
        self.protocol_tools = parts.protocol_tools;
        self.meta_map = parts.meta_map;
        self.tool_values = parts.tool_values;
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

    /// 返回构建期序列化的 tools/list 单项。
    pub fn tool_values(&self) -> &[Value] {
        &self.tool_values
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
    aggregate_tool_values: Arc<[Value]>,
    tool_index: HashMap<String, ToolIndexEntry>,
}

#[derive(Debug, Clone)]
struct ToolIndexEntry {
    service: Arc<McpServiceRuntime>,
    meta: Arc<McpRouteMetaInfo>,
}

impl McpRegistry {
    pub fn new(services: Vec<Arc<McpServiceRuntime>>) -> Self {
        let map = services.into_iter().map(|s| (s.id.clone(), s)).collect();
        Self::new_from_map(map)
    }

    pub fn new_from_map(services: HashMap<String, Arc<McpServiceRuntime>>) -> Self {
        let (aggregate_tool_values, tool_index) = build_indexes(&services);
        Self {
            services,
            aggregate_tool_values,
            tool_index,
        }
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
    /// 返回 `(service_id, tool)` 序列。聚合入口的工具名是 `{service_id}_{tool}`
    /// (见 dispatcher),因此去重必须按**聚合全名**而非裸工具名:两个服务都含
    /// 同名工具(如 `a_get`/`b_get`)时,两者都要展示,否则客户端无法发现
    /// 实际可调用的工具(分发 [`find_service_by_tool`] 按全名前缀匹配)。
    ///
    /// 仅在 id 互为前缀、聚合名真正冲突时(服务 `a` 的工具 `b_c` 与服务 `a_b`
    /// 的工具 `c` 都折叠为 `a_b_c`),保留**最长 id 前缀**服务的定义——服务按
    /// id 降序排列、先出现者胜,恰好与 [`find_service_by_tool`] 的最长前缀
    /// 分发规则一致,客户端按 tools/list 展示的 schema 传参不会执行到别的工具。
    pub fn aggregate_tools(&self) -> Vec<(&str, &Arc<rmcp::model::Tool>)> {
        let mut seen = HashSet::new();
        let mut services: Vec<&Arc<McpServiceRuntime>> =
            self.services.values().filter(|s| s.enabled).collect();
        services.sort_by(|a, b| b.id.cmp(&a.id));
        services
            .into_iter()
            .flat_map(|s| s.protocol_tools.iter().map(move |t| (s.id.as_str(), t)))
            .filter(|(svc, t)| seen.insert(format!("{svc}_{}", t.name)))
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
        self.tool_index
            .get(full_name)
            .map(|entry| (&entry.service, &entry.meta))
    }

    /// 返回构建期聚合后的 tools/list 快照。
    pub fn aggregate_tool_values(&self) -> &[Value] {
        &self.aggregate_tool_values
    }

    /// 是否没有任何 MCP 服务。
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}

fn serialize_tool_value(tool: &rmcp::model::Tool) -> Value {
    serde_json::to_value(tool).unwrap_or_else(|error| {
        log::error!(
            "序列化 MCP 工具 [name={}] 失败，tools/list 将使用空对象兜底: {}",
            tool.name,
            error
        );
        Value::Object(serde_json::Map::new())
    })
}

fn build_indexes(
    services: &HashMap<String, Arc<McpServiceRuntime>>,
) -> (Arc<[Value]>, HashMap<String, ToolIndexEntry>) {
    let mut tool_index = HashMap::new();
    for service in services.values().filter(|service| service.enabled) {
        for (tool_name, meta) in &service.meta_map {
            let full_name = format!("{}_{}", service.id, tool_name);
            let replace = tool_index
                .get(&full_name)
                .is_none_or(|entry: &ToolIndexEntry| service.id.len() > entry.service.id.len());
            if replace {
                tool_index.insert(
                    full_name,
                    ToolIndexEntry {
                        service: service.clone(),
                        meta: meta.clone(),
                    },
                );
            }
        }
    }

    let mut enabled: Vec<&Arc<McpServiceRuntime>> = services
        .values()
        .filter(|service| service.enabled)
        .collect();
    enabled.sort_by(|a, b| b.id.cmp(&a.id));
    let total_tools = enabled
        .iter()
        .map(|service| service.protocol_tools.len())
        .sum();
    let mut seen = HashSet::with_capacity(total_tools);
    let mut aggregate_values = Vec::with_capacity(total_tools);
    for service in enabled {
        for (idx, tool) in service.protocol_tools.iter().enumerate() {
            let full_name = format!("{}_{}", service.id, tool.name);
            if !seen.insert(full_name.clone()) {
                continue;
            }
            let mut value = service.tool_values[idx].clone();
            value["name"] = Value::String(full_name);
            aggregate_values.push(value);
        }
    }
    (aggregate_values.into(), tool_index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openapi::ParsedToolPair;
    use crate::tools::McpRouteMetaInfo;

    fn service(id: &str, tool_names: &[&str]) -> Arc<McpServiceRuntime> {
        let pairs: Vec<ParsedToolPair> = tool_names
            .iter()
            .map(|name| ParsedToolPair {
                protocol_tool: rmcp::model::Tool::new(
                    (*name).to_string(),
                    "desc",
                    Arc::new(serde_json::Map::new()),
                ),
                route_meta: McpRouteMetaInfo {
                    tool_name: (*name).to_string(),
                    description: "desc".to_string(),
                    input_schema: Default::default(),
                    method: http::Method::GET,
                    uri: "/t".to_string(),
                    params_mapping: vec![],
                    headers: vec![],
                },
            })
            .collect();
        Arc::new(McpServiceRuntime::new(
            id.to_string(),
            true,
            Some(format!("{id}-svc")),
            pairs,
        ))
    }

    #[test]
    fn aggregate_tools_keeps_same_named_tools_of_different_services() {
        // 回归:旧实现对重名工具按裸名去重,服务 a/b 都含工具 get 时,
        // tools/list 只出现 b_get,a_get 消失;但 a_get 实际可被 tools/call
        // 分发(按全名前缀匹配),客户端因此无法发现它。
        let reg = McpRegistry::new(vec![service("a", &["get"]), service("b", &["get"])]);
        let names: Vec<String> = reg
            .aggregate_tools()
            .into_iter()
            .map(|(svc, t)| format!("{svc}_{}", t.name))
            .collect();
        assert_eq!(names, vec!["b_get", "a_get"], "两个聚合工具都应展示");
        let precomputed_names: Vec<&str> = reg
            .aggregate_tool_values()
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(precomputed_names, vec!["b_get", "a_get"]);
    }

    #[test]
    fn aggregate_tools_prefix_collision_keeps_longest_id() {
        // 服务 a 的工具 b_c 与服务 a_b 的工具 c 聚合名同为 a_b_c:
        // tools/list 与 tools/call 分发(find_service_by_tool)都必须选中 a_b
        // 的定义(id 最长前缀优先),否则客户端按展示的 schema 调用会打到别的工具。
        let reg = McpRegistry::new(vec![service("a", &["b_c"]), service("a_b", &["c"])]);
        let aggregated = reg.aggregate_tools();
        assert_eq!(aggregated.len(), 1, "聚合名冲突时应只保留一个定义");
        let (svc, t) = aggregated[0];
        assert_eq!(svc, "a_b", "应保留最长 id 前缀服务的定义");
        assert_eq!(t.name, "c");

        // 与分发规则核对:find_service_by_tool("a_b_c") 也必须选中 a_b
        let (found_svc, _) = reg.find_service_by_tool("a_b_c").expect("应能反查");
        assert_eq!(found_svc.id, "a_b", "分发与 tools/list 展示必须一致");
    }
}
