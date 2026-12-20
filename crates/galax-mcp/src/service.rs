//! MCP 服务运行时实体与注册表(工具表 + 关联上游)。
//!
//! 由 `galax-core` 在构建 `GatewayState` 时,从 `McpServiceConfig` + OpenAPI 解析结果
//! 装配,随 `ArcSwap` 热更新。分发器与 `galax-core` 转发链通过本类型查询工具与上游。

use crate::governance::McpToolGovernor;
use crate::openapi::ParsedToolPair;
use crate::tools::McpRouteMetaInfo;
use galax_model::McpToolGovernanceConfig;
use rmcp::model::Tool;
#[cfg(test)]
use serde_json::Value;
use serde_json::value::RawValue;
use std::borrow::Cow;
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
    /// 构建期预序列化的原始 JSON 切片，供 `tools/list` 热路径零深拷贝直出。
    tool_raw_values: Arc<[Box<RawValue>]>,
    /// 工具级治理引擎（RBAC 权限控制、有界令牌桶限流与审计）。
    governor: Arc<McpToolGovernor>,
}

/// 编译后的工具集合：协议工具、转发元数据索引与预序列化原始 JSON 一次性构建完成，
/// 可在预取结果重试与快照重建之间以轻量 `Arc` 指针克隆复用，避免重复解析与序列化。
#[derive(Debug, Clone)]
pub(crate) struct CompiledToolParts {
    protocol_tools: Vec<Arc<Tool>>,
    meta_map: HashMap<String, Arc<McpRouteMetaInfo>>,
    tool_raw_values: Arc<[Box<RawValue>]>,
}

/// 预取的 MCP 服务工具集合（公开不透明句柄，供跨层传递已编译工具，避免重复序列化）。
#[derive(Debug, Clone)]
pub struct PrefetchedTools {
    pub(crate) parts: CompiledToolParts,
}

impl PrefetchedTools {
    /// 从解析得到的工具对直接编译为可复用工具集合。
    pub(crate) fn from_pairs(pairs: Vec<ParsedToolPair>) -> Self {
        Self {
            parts: McpServiceRuntime::compile_tools(pairs),
        }
    }
}

impl McpServiceRuntime {
    /// 编译解析结果：每个工具单次直接序列化为 `RawValue`，消除 `Value` 中转与二次序列化。
    pub(crate) fn compile_tools(pairs: Vec<ParsedToolPair>) -> CompiledToolParts {
        let mut protocol_tools = Vec::with_capacity(pairs.len());
        let mut meta_map = HashMap::with_capacity(pairs.len());
        let mut tool_raw_values = Vec::with_capacity(pairs.len());

        for pair in pairs {
            let p_tool = Arc::new(pair.protocol_tool);
            let r_meta = Arc::new(pair.route_meta);
            tool_raw_values.push(serialize_tool_raw(p_tool.as_ref()));
            protocol_tools.push(p_tool);
            meta_map.insert(r_meta.tool_name.clone(), r_meta);
        }

        CompiledToolParts {
            protocol_tools,
            meta_map,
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
        let parts = Self::compile_tools(pairs);
        Self::from_compiled_parts(id, enabled, upstream, parts)
    }

    /// 从已编译工具集合构造运行时实体，仅克隆指针级句柄避免工具数据重复序列化。
    pub(crate) fn from_compiled_parts(
        id: String,
        enabled: bool,
        upstream: Option<String>,
        parts: CompiledToolParts,
    ) -> Self {
        Self {
            id,
            enabled,
            upstream,
            protocol_tools: parts.protocol_tools,
            meta_map: parts.meta_map,
            tool_raw_values: parts.tool_raw_values,
            governor: Arc::new(McpToolGovernor::default()),
        }
    }

    /// 绑定工具级治理配置（RBAC、限流与审计）。
    pub fn with_governance(mut self, config: &McpToolGovernanceConfig) -> Self {
        self.governor = Arc::new(McpToolGovernor::from_config(config));
        self
    }

    /// 绑定工具级治理配置；若前置快照中存在等价配置治理器则直接复用，避免配置热重载清空限流配额。
    pub fn with_governance_reusing(
        mut self,
        config: &McpToolGovernanceConfig,
        previous: Option<&Arc<McpToolGovernor>>,
    ) -> Self {
        if let Some(prev) = previous
            && prev.matches_config(config)
        {
            self.governor = Arc::clone(prev);
        } else {
            self.governor = Arc::new(McpToolGovernor::from_config(config));
        }
        self
    }

    /// 返回当前服务的工具级治理引擎引用。
    pub fn governor(&self) -> &McpToolGovernor {
        &self.governor
    }

    /// 返回当前服务的工具级治理引擎共享句柄（供跨代际配置复用）。
    pub(crate) fn governor_arc(&self) -> &Arc<McpToolGovernor> {
        &self.governor
    }

    /// 复用旧服务已编译工具集合，仅更新服务元数据（上游等），避免重新解析与序列化。
    pub(crate) fn reuse_from(
        old: &McpServiceRuntime,
        id: String,
        enabled: bool,
        upstream: Option<String>,
    ) -> Self {
        Self::from_compiled_parts(
            id,
            enabled,
            upstream,
            CompiledToolParts {
                protocol_tools: old.protocol_tools.clone(),
                meta_map: old.meta_map.clone(),
                tool_raw_values: Arc::clone(&old.tool_raw_values),
            },
        )
    }

    /// 更新/替换服务持有的工具集合。
    pub fn update_tools(&mut self, pairs: Vec<ParsedToolPair>) {
        let parts = Self::compile_tools(pairs);
        self.protocol_tools = parts.protocol_tools;
        self.meta_map = parts.meta_map;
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
        let (aggregate_tool_raw_values, tool_index) = build_indexes(&services);
        Self {
            services,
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

    /// 返回构建期聚合后的 tools/list 原始 JSON 切片。
    pub fn aggregate_tool_raw_values(&self) -> &Arc<[Box<RawValue>]> {
        &self.aggregate_tool_raw_values
    }

    /// 是否没有任何 MCP 服务。
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}

/// 将工具直接序列化为原始 JSON，失败时回退空对象并记录错误日志。
fn serialize_tool_raw(tool: &rmcp::model::Tool) -> Box<RawValue> {
    serde_json::value::to_raw_value(tool).unwrap_or_else(|error| {
        log::error!(
            "序列化 MCP 工具 [name={}] 失败，tools/list 将使用空对象兜底: {}",
            tool.name,
            error
        );
        RawValue::from_string("{}".to_string()).unwrap_or_else(|_| {
            RawValue::from_string("{}".to_string()).expect("常量空对象必为合法 JSON RawValue")
        })
    })
}

type IndexedRegistryParts = (Arc<[Box<RawValue>]>, HashMap<String, ToolIndexEntry>);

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
    let mut aggregate_raw_values = Vec::with_capacity(total_tools);
    for service in enabled {
        for tool in &service.protocol_tools {
            let full_name = format!("{}_{}", service.id, tool.name);
            if !seen.insert(full_name.clone()) {
                continue;
            }
            let mut aggregate_tool = (**tool).clone();
            aggregate_tool.name = Cow::Owned(full_name);
            aggregate_raw_values.push(serialize_tool_raw(&aggregate_tool));
        }
    }
    (aggregate_raw_values.into(), tool_index)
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
        let precomputed_names: Vec<String> = reg
            .aggregate_tool_raw_values()
            .iter()
            .filter_map(|raw| {
                serde_json::from_str::<Value>(raw.get())
                    .ok()?
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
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
        let aggregated = reg.aggregate_tool_raw_values();
        assert_eq!(aggregated.len(), 1, "聚合名冲突时应只保留一个定义");

        // 与分发规则核对:find_service_by_tool("a_b_c") 也必须选中 a_b
        let (found_svc, found_tool) = reg.find_service_by_tool("a_b_c").expect("应能反查");
        assert_eq!(found_svc.id, "a_b", "分发与 tools/list 展示必须一致");
        assert_eq!(found_tool.tool_name, "c");
    }
}
