use std::sync::Arc;

use galax_mcp::McpMemoryBudget;
use galax_plugin::BodyMemoryBudget;
use galax_plugin::ResponseCachePool;

use crate::metrics::GatewayMetrics;

/// 网关实例级有状态资源。
///
/// 这些资源不随配置代际重建而替换：Body/MCP 预算、响应缓存池与会话状态必须在热更新后
/// 保持连续。每种资源只属于一个 [`super::Gateway`]，从而支持同进程多网关、并行测试和
/// 嵌入式部署时互不串台。
pub(crate) struct GatewayResources {
    pub(crate) body_budget: BodyMemoryBudget,
    pub(crate) mcp_request_budget: McpMemoryBudget,
    pub(crate) mcp_response_budget: McpMemoryBudget,
    pub(crate) mcp_sse_budget: McpMemoryBudget,
    pub(crate) response_cache: Arc<ResponseCachePool>,
    pub(crate) metrics: Arc<GatewayMetrics>,
}

impl Default for GatewayResources {
    fn default() -> Self {
        Self {
            body_budget: BodyMemoryBudget::default(),
            mcp_request_budget: McpMemoryBudget::new(128 * 1024 * 1024),
            mcp_response_budget: McpMemoryBudget::new(128 * 1024 * 1024),
            mcp_sse_budget: McpMemoryBudget::new(64 * 1024 * 1024),
            response_cache: Arc::new(ResponseCachePool::default()),
            metrics: Arc::new(GatewayMetrics::default()),
        }
    }
}
