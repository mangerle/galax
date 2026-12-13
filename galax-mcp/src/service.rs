//! MCP 服务运行时实体与注册表(工具表 + 关联上游)。
//!
//! 由 `galax-core` 在构建 `GatewayState` 时,从 `McpServiceConfig` + OpenAPI 解析结果
//! 装配,随 `ArcSwap` 热更新。分发器与 `galax-core` 转发链通过本类型查询工具与上游。

use crate::openapi::ParsedToolPair;
use crate::tools::McpRouteMetaInfo;
use rmcp::model::Tool;
use serde_json::Value;
use serde_json::value::RawValue;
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
    /// 构建期序列化的 tools/list 单项，避免每次分页请求重复序列化（供控制台复用）。
    tool_values: Arc<[Value]>,
    /// 构建期预序列化的原始 JSON 切片，供 `tools/list` 热路径零深拷贝直出。
    tool_raw_values: Arc<[Box<RawValue>]>,
}

struct CompiledToolParts {
    protocol_tools: Vec<Arc<Tool>>,
    meta_map: HashMap<String, Arc<McpRouteMetaInfo>>,
    tool_values: Arc<[Value]>,
    tool_raw_values: Arc<[Box<RawValue>]>,
}

impl McpServiceRuntime {
    fn compile_tool_parts(pairs: Vec<ParsedToolPair>) -> CompiledToolParts {
        let mut protocol_tools = Vec::with_capacity(pairs.len());
        let mut meta_map = HashMap::with_capacity(pairs.len());
        let mut tool_values = Vec::with_capacity(pairs.len());
        let mut tool_raw_values = Vec::with_capacity(pairs.len());

        for pair in pairs {
            let p_tool = Arc::new(pair.protocol_tool);
            let r_meta = Arc::new(pair.route_meta);
            let val = serialize_tool_value(p_tool.as_ref());
            tool_raw_values.push(value_to_raw_value(&val));
            tool_values.push(val);
            protocol_tools.push(p_tool);
            meta_map.insert(r_meta.tool_name.clone(), r_meta);
        }

        CompiledToolParts {
            protocol_tools,
            meta_map,
            tool_values: tool_values.into(),
            tool_raw_values: tool_raw_values.into(),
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
            tool_raw_values: parts.tool_raw_values,
        }
    }

    /// 更新/替换服务持有的工具集合。
    pub fn update_tools(&mut self, pairs: Vec<ParsedToolPair>) {
        let parts = Self::compile_tool_parts(pairs);
        self.protocol_tools = parts.protocol_tools;
        self.meta_map = parts.meta_map;
        self.tool_values = parts.tool_values;
        self.tool_raw_values = parts.tool_raw_values;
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

    /// 返回构建期预序列化的原始 JSON 工具切片（供分页响应零拷贝借用）。
    pub fn tool_raw_values(&self) -> &Arc<[Box<RawValue>]> {
        &self.tool_raw_values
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
    aggregate_tool_raw_values: Arc<[Box<RawValue>]>,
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
        let (aggregate_tool_values, aggregate_tool_raw_values, tool_index) =
            build_indexes(&services);
        Self {
            services,
            aggregate_tool_values,
            aggregate_tool_raw_values,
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

    /// 返回构建期聚合后的 tools/list 原始 JSON 切片。
    pub fn aggregate_tool_raw_values(&self) -> &Arc<[Box<RawValue>]> {
        &self.aggregate_tool_raw_values
    }

    /// 是否没有任何 MCP 服务。
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}

fn value_to_raw_value(value: &Value) -> Box<RawValue> {
    let serialized = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    RawValue::from_string(serialized).unwrap_or_else(|_| {
        RawValue::from_string("{}".to_string()).expect("\"{}\" 必为合法 JSON RawValue")
    })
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

type IndexedRegistryParts = (
    Arc<[Value]>,
    Arc<[Box<RawValue>]>,
    HashMap<String, ToolIndexEntry>,
);

fn build_indexes(services: &HashMap<String, Arc<McpServiceRuntime>>) -> IndexedRegistryParts {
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
    let mut aggregate_raw_values = Vec::with_capacity(total_tools);
    for service in enabled {
        for (idx, tool) in service.protocol_tools.iter().enumerate() {
            let full_name = format!("{}_{}", service.id, tool.name);
            if !seen.insert(full_name.clone()) {
                continue;
            }
            let mut value = service.tool_values[idx].clone();
            value["name"] = Value::String(full_name);
            aggregate_raw_values.push(value_to_raw_value(&value));
            aggregate_values.push(value);
        }
    }
    (
        aggregate_values.into(),
        aggregate_raw_values.into(),
        tool_index,
    )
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
        let precomputed_names: Vec<&str> = reg
            .aggregate_tool_values()
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            precomputed_names,
            vec!["b_get", "a_get"],
            "两个聚合工具都应展示"
        );
    }

    #[test]
    fn aggregate_tools_prefix_collision_keeps_longest_id() {
        // 服务 a 的工具 b_c 与服务 a_b 的工具 c 聚合名同为 a_b_c:
        // tools/list 与 tools/call 分发(find_service_by_tool)都必须选中 a_b
        // 的定义(id 最长前缀优先),否则客户端按展示的 schema 调用会打到别的工具。
        let reg = McpRegistry::new(vec![service("a", &["b_c"]), service("a_b", &["c"])]);
        let aggregated = reg.aggregate_tool_values();
        assert_eq!(aggregated.len(), 1, "聚合名冲突时应只保留一个定义");

        // 与分发规则核对:find_service_by_tool("a_b_c") 也必须选中 a_b
        let (found_svc, found_tool) = reg.find_service_by_tool("a_b_c").expect("应能反查");
        assert_eq!(found_svc.id, "a_b", "分发与 tools/list 展示必须一致");
        assert_eq!(found_tool.tool_name, "c");
    }
}
