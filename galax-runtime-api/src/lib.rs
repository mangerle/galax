//! Galax 数据面运行时契约。
//!
//! 控制面与控制台只依赖本 crate 的读写接口，不依赖具体 Pingora 引擎实现。这样既避免
//! 控制面反向绑定 `galax-core` 内部结构，也允许测试使用轻量运行时替身验证编排逻辑。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use prometheus::proto::MetricFamily;
use tokio_util::sync::CancellationToken;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_discovery::CompositeDiscoveryClient;
use galax_lb::ServiceLoadBalancer;
use galax_mcp::McpGatewaySnapshot;
use galax_mcp::openapi::ParsedToolPair;
use galax_model::{RuntimeConfig, TimeoutConfig};

/// 网关生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecycleState {
    /// 配置尚未完成首次提交，数据面拒绝接收流量。
    Starting = 0,
    /// 配置已提交，数据面接受流量。
    Ready = 1,
    /// 网关正在优雅停机，不再接受新请求。
    Draining = 2,
    /// 控制面发生不可恢复故障，数据面拒绝接收新流量。
    Failed = 3,
}

impl LifecycleState {
    /// 返回适合日志与可观测性输出的小写状态名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Failed => "failed",
        }
    }

    /// 只有就绪状态允许数据面接收新请求。
    pub const fn accepts_requests(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// 数据面只读查询模型。
pub trait RuntimeReadModel: Send + Sync {
    /// 当前生命周期状态。
    fn lifecycle(&self) -> LifecycleState;

    /// 是否已完成首次有效配置提交。
    fn is_ready(&self) -> bool {
        self.lifecycle().accepts_requests()
    }

    /// 当前生效路由总数。
    fn route_count(&self) -> usize;

    /// 当前运行快照已应用的实例内本地修订号。
    fn applied_local_revision(&self) -> u64;

    /// 配置快照重建失败累计次数。
    fn rebuild_fail_count(&self) -> u64;

    /// 当前 MCP 只读快照。
    fn mcp_snapshot(&self) -> Arc<McpGatewaySnapshot>;

    /// 汇总当前网关实例的 Prometheus 指标。
    fn metric_families(&self) -> Vec<MetricFamily>;

    /// 当前活跃负载均衡器快照。
    fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>>;

    /// 控制面与控制台共享的服务发现客户端。
    fn discovery_client(&self) -> Arc<CompositeDiscoveryClient>;
}

/// 生命周期控制接口。
pub trait LifecycleControl: Send + Sync {
    /// 获取可克隆的全局停机令牌。
    fn shutdown_token(&self) -> CancellationToken;

    /// 进入优雅停机。
    fn shutdown(&self);

    /// 进入不可恢复故障状态。
    fn fail(&self);
}

/// 控制面所需的运行态写入接口。
#[async_trait]
pub trait ControlPlaneRuntime: RuntimeReadModel + LifecycleControl {
    /// 全量应用动态配置。
    async fn apply_dynamic(
        &self,
        config: Arc<RuntimeConfig>,
        local_revision: u64,
    ) -> anyhow::Result<()>;

    /// 按变更维度应用动态配置事件。
    async fn apply_config_events(
        &self,
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
        local_revision: u64,
    );

    /// 热更新全局超时基线。
    async fn update_global_timeouts(&self, timeout: &TimeoutConfig) -> anyhow::Result<()>;

    /// 替换服务发现派生的服务名集合。
    async fn replace_discovered_services(
        &self,
        services: std::collections::HashSet<String>,
    ) -> bool;

    /// 是否存在等待重试的脏维度。
    fn has_pending_dirty(&self) -> bool;

    /// 标记网关已完成权威配置提交。
    fn mark_ready(&self);

    /// 获取当前数据面基础配置快照。
    fn base_config(&self) -> Arc<RuntimeConfig>;

    /// 更新单个 MCP 服务的工具表，返回是否真正生效。
    fn update_mcp_service_tools(&self, service_id: &str, pairs: Vec<ParsedToolPair>) -> bool;
}
