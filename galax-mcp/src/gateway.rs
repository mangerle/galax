use std::sync::Arc;

use galax_common::{McpGlobalConfig, McpServiceConfig, SseEndpointMode};

use crate::openapi::{ParsedToolPair, PrefetchedOpenapi, build_registry};
use crate::protocol::{EndpointMatch, McpCustomPath, match_endpoint_custom};
use crate::service::McpRegistry;

/// 数据面单次请求消费的不可变 MCP 全局快照。
///
/// # 设计原理（Why）
/// 服务注册表、自定义路径表、统一前缀与 SSE 端点模式必须来自同一配置版本。
/// 将四者收敛为一个 `Arc` 快照后，请求只需一次原子加载即可获得完整视图，
/// 热更新也不会出现“新注册表配旧前缀”的撕裂窗口。
#[derive(Clone)]
pub struct McpGatewaySnapshot {
    registry: Arc<McpRegistry>,
    custom_paths: Arc<Vec<McpCustomPath>>,
    path_prefix: Arc<str>,
    sse_endpoint_mode: SseEndpointMode,
}

impl Default for McpGatewaySnapshot {
    fn default() -> Self {
        Self {
            registry: Arc::new(McpRegistry::default()),
            custom_paths: Arc::new(Vec::new()),
            path_prefix: Arc::from(galax_common::DEFAULT_PATH_PREFIX),
            sse_endpoint_mode: SseEndpointMode::default(),
        }
    }
}

impl McpGatewaySnapshot {
    /// 根据 MCP 全局配置、服务配置与锁外预取结果构建完整快照。
    pub fn build(
        global: &McpGlobalConfig,
        services: &[McpServiceConfig],
        prefetched: &PrefetchedOpenapi,
    ) -> Self {
        Self {
            registry: Arc::new(build_registry(services, prefetched)),
            custom_paths: Arc::new(build_custom_paths(services)),
            path_prefix: Arc::from(global.path_prefix.as_str()),
            sse_endpoint_mode: global.sse_endpoint_mode,
        }
    }

    /// 返回 MCP 服务注册表。
    pub fn registry(&self) -> &Arc<McpRegistry> {
        &self.registry
    }

    /// 返回统一端点前缀。
    pub fn path_prefix(&self) -> &str {
        &self.path_prefix
    }

    /// 返回 SSE 端点模式。
    pub fn sse_endpoint_mode(&self) -> SseEndpointMode {
        self.sse_endpoint_mode
    }

    /// 匹配请求路径是否为 MCP 端点。
    pub fn match_endpoint(&self, path: &str) -> EndpointMatch {
        match_endpoint_custom(path, &self.path_prefix, &self.custom_paths)
    }

    /// 更新单个服务的工具表并返回新快照；服务不存在时返回 `None`。
    pub fn update_tools(&self, service_id: &str, pairs: Vec<ParsedToolPair>) -> Option<Arc<Self>> {
        let mut services = self.registry.services_map().clone();
        let runtime = services.get(service_id)?;
        let mut runtime = (**runtime).clone();
        runtime.update_tools(pairs);
        services.insert(service_id.to_string(), Arc::new(runtime));
        Some(Arc::new(Self {
            registry: Arc::new(McpRegistry::new_from_map(services)),
            custom_paths: self.custom_paths.clone(),
            path_prefix: self.path_prefix.clone(),
            sse_endpoint_mode: self.sse_endpoint_mode,
        }))
    }
}

/// 构建 MCP 自定义路径表：仅收录启用且配置非空 `base_path` 的服务。
fn build_custom_paths(services: &[McpServiceConfig]) -> Vec<McpCustomPath> {
    services
        .iter()
        .filter(|service| service.enabled)
        .filter_map(|service| {
            let base_path = service.base_path.as_deref()?.trim_end_matches('/');
            if base_path.is_empty() {
                return None;
            }
            Some(McpCustomPath {
                id: service.id.clone(),
                base_path: base_path.to_string(),
                sse_path: format!("{base_path}/sse"),
                messages_path: format!("{base_path}/messages"),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_snapshot_matches_default_prefix_only() {
        let snapshot = McpGatewaySnapshot::default();
        assert!(snapshot.registry().is_empty());
        assert!(matches!(
            snapshot.match_endpoint("/mcp-servers"),
            EndpointMatch::StreamableHttp { service_name: None }
        ));
    }
}
