use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use galax_model::{
    McpGlobalConfig, McpServiceConfig, McpUpstreamTarget, ServiceConfig, SseEndpointMode,
    UpstreamProtocol, parse_mcp_upstream,
};

use crate::openapi::{
    ParsedToolPair, PrefetchedOpenapi, build_registry, build_registry_with_reuse,
};
use crate::protocol::{EndpointMatch, McpCustomPath, match_endpoint_custom};
use crate::service::McpRegistry;

/// 数据面单次请求消费的不可变 MCP 全局快照。
///
/// # 设计原理（Why）
/// 服务注册表、自定义路径表、统一前缀与 SSE 端点模式必须来自同一配置版本。
/// 将四者收敛为一个 `Arc` 快照后，请求只需一次原子加载即可获得完整视图，
/// 热更新也不会出现“新注册表配旧前缀”的撕裂窗口。
#[derive(Clone, Debug)]
pub struct McpGatewaySnapshot {
    registry: Arc<McpRegistry>,
    custom_paths: Arc<Vec<McpCustomPath>>,
    path_prefix: Arc<str>,
    sse_endpoint_mode: SseEndpointMode,
    response_buffer_limit: usize,
    upstream_configs: Arc<HashMap<String, McpUpstreamConfig>>,
}

/// MCP 上游传输配置快照。
///
/// 在配置提交阶段从服务级配置中预取，避免 `tools/call` 请求热路径再次读取完整
/// `RuntimeConfig.services`。服务级超时策略统一由网关代际 `PolicySnapshot` 的
/// [`ServiceRuntimePolicy`](galax_model) 预计算并复用，不在本快照重复保存第二份。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpUpstreamConfig {
    /// 是否启用上游 TLS。
    pub tls: bool,
    /// 上游协议类型。
    pub protocol: UpstreamProtocol,
}

impl Default for McpGatewaySnapshot {
    fn default() -> Self {
        Self {
            registry: Arc::new(McpRegistry::default()),
            custom_paths: Arc::new(Vec::new()),
            path_prefix: Arc::from(galax_model::DEFAULT_PATH_PREFIX),
            sse_endpoint_mode: SseEndpointMode::default(),
            response_buffer_limit: galax_model::DEFAULT_MCP_RESPONSE_BUFFER_LIMIT,
            upstream_configs: Arc::new(HashMap::new()),
        }
    }
}

impl McpGatewaySnapshot {
    /// 根据 MCP 全局配置、服务配置与锁外预取结果构建完整快照。
    pub fn build(
        global: &McpGlobalConfig,
        service_configs: &BTreeMap<String, ServiceConfig>,
        mcp_services: &[McpServiceConfig],
        prefetched: &PrefetchedOpenapi,
    ) -> Self {
        Self {
            registry: Arc::new(build_registry(mcp_services, prefetched)),
            custom_paths: Arc::new(build_custom_paths(mcp_services)),
            path_prefix: Arc::from(global.path_prefix.as_str()),
            sse_endpoint_mode: global.sse_endpoint_mode,
            response_buffer_limit: global.response_buffer_limit,
            upstream_configs: Arc::new(build_upstream_configs(service_configs, mcp_services)),
        }
    }

    /// 基于前置快照与本次变更服务的预取结果构建下一代快照。
    ///
    /// 未出现在 `prefetched` 中的服务沿用旧注册表的已编译工具集合，仅刷新服务元数据；
    /// 全局端点与路径配置按新配置重建，避免未变更服务的 OpenAPI 重复拉取与序列化。
    pub fn build_next(
        &self,
        global: &McpGlobalConfig,
        service_configs: &BTreeMap<String, ServiceConfig>,
        mcp_services: &[McpServiceConfig],
        prefetched: &PrefetchedOpenapi,
    ) -> Self {
        Self {
            registry: Arc::new(build_registry_with_reuse(
                mcp_services,
                prefetched,
                Some(&self.registry),
            )),
            custom_paths: Arc::new(build_custom_paths(mcp_services)),
            path_prefix: Arc::from(global.path_prefix.as_str()),
            sse_endpoint_mode: global.sse_endpoint_mode,
            response_buffer_limit: global.response_buffer_limit,
            upstream_configs: Arc::new(build_upstream_configs(service_configs, mcp_services)),
        }
    }

    /// 仅刷新上游服务传输配置（TLS/协议），复用全部已编译工具注册表与端点配置。
    ///
    /// 服务级配置（SERVICES 维度）变更只需更新 `upstream_configs`，无需重建 MCP 工具表。
    pub fn with_upstream_configs(
        &self,
        service_configs: &BTreeMap<String, ServiceConfig>,
        mcp_services: &[McpServiceConfig],
    ) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            custom_paths: Arc::clone(&self.custom_paths),
            path_prefix: Arc::clone(&self.path_prefix),
            sse_endpoint_mode: self.sse_endpoint_mode,
            response_buffer_limit: self.response_buffer_limit,
            upstream_configs: Arc::new(build_upstream_configs(service_configs, mcp_services)),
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

    /// 返回 MCP 上游响应体缓冲上限。
    pub fn response_buffer_limit(&self) -> usize {
        self.response_buffer_limit
    }

    /// 查询 MCP 上游服务传输配置。
    pub fn upstream_config(&self, service_name: &str) -> Option<McpUpstreamConfig> {
        self.upstream_configs.get(service_name).cloned()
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
            response_buffer_limit: self.response_buffer_limit,
            upstream_configs: self.upstream_configs.clone(),
        }))
    }
}

/// 预取 MCP 服务引用到的上游传输配置。
fn build_upstream_configs(
    service_configs: &BTreeMap<String, ServiceConfig>,
    mcp_services: &[McpServiceConfig],
) -> HashMap<String, McpUpstreamConfig> {
    let mut result = HashMap::new();
    for service in mcp_services {
        let Some(raw_upstream) = service.upstream.as_deref() else {
            continue;
        };
        let Some(service_name) = normalize_upstream_service(raw_upstream) else {
            continue;
        };
        let Some(config) = service_configs.get(&service_name) else {
            continue;
        };
        result.insert(
            service_name,
            McpUpstreamConfig {
                tls: config.tls,
                protocol: config.protocol,
            },
        );
    }
    result
}

/// 将 MCP upstream 配置归一化为服务级配置使用的裸服务名。
fn normalize_upstream_service(raw_upstream: &str) -> Option<String> {
    match parse_mcp_upstream(raw_upstream) {
        McpUpstreamTarget::LoadBalance { service_name, .. } if !service_name.is_empty() => {
            Some(service_name)
        }
        McpUpstreamTarget::LoadBalance { .. }
        | McpUpstreamTarget::InvalidDirect
        | McpUpstreamTarget::InvalidMcpScheme => None,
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

    #[test]
    fn snapshot_prefetches_response_limit_and_upstream_transport() {
        let global = McpGlobalConfig {
            response_buffer_limit: 4096,
            ..Default::default()
        };
        let mut service_configs = BTreeMap::new();
        service_configs.insert(
            "petstore-service".to_string(),
            ServiceConfig {
                tls: true,
                protocol: UpstreamProtocol::Http2,
                ..Default::default()
            },
        );
        let mcp_services = vec![McpServiceConfig {
            id: "petstore".to_string(),
            enabled: false,
            description: None,
            base_path: None,
            openapi: galax_model::OpenapiConfig {
                source: galax_model::OpenapiLocation::Local {
                    path: "unused.yaml".to_string(),
                },
                include: Vec::new(),
                exclude: Vec::new(),
            },
            upstream: Some("lb://petstore-service".to_string()),
            tool_governance: Default::default(),
        }];

        let snapshot = McpGatewaySnapshot::build(
            &global,
            &service_configs,
            &mcp_services,
            &PrefetchedOpenapi::new(),
        );
        assert_eq!(snapshot.response_buffer_limit(), 4096);
        let upstream = snapshot
            .upstream_config("petstore-service")
            .expect("应预取 MCP 上游传输配置");
        assert!(upstream.tls);
        assert_eq!(upstream.protocol, UpstreamProtocol::Http2);
    }

    #[test]
    fn upstream_service_normalization_supports_lb_and_bare_names() {
        assert_eq!(
            normalize_upstream_service("lb://svc-a").as_deref(),
            Some("svc-a")
        );
        assert_eq!(
            normalize_upstream_service("bare-service").as_deref(),
            Some("bare-service")
        );
        assert!(normalize_upstream_service("https://example.com").is_none());
    }
}
