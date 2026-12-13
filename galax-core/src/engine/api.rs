use std::collections::HashMap;
use std::collections::HashSet;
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
use galax_runtime_api::{ControlPlaneRuntime, LifecycleControl, LifecycleState, RuntimeReadModel};

use super::Gateway;

impl RuntimeReadModel for Gateway {
    fn lifecycle(&self) -> LifecycleState {
        Gateway::lifecycle(self)
    }

    fn route_count(&self) -> usize {
        Gateway::route_count(self)
    }

    fn applied_local_revision(&self) -> u64 {
        Gateway::applied_local_revision(self)
    }

    fn rebuild_fail_count(&self) -> u64 {
        Gateway::rebuild_fail_count(self)
    }

    fn mcp_snapshot(&self) -> Arc<McpGatewaySnapshot> {
        self.engine.state.load().mcp.clone()
    }

    fn metric_families(&self) -> Vec<MetricFamily> {
        let mut families = self.engine.resources.metrics.registry.gather();
        families.extend(self.engine.lb_registry().metrics().gather());
        families.extend(self.engine.discovery_client_handle().metrics().gather());
        families
    }

    fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        self.engine.lb_registry().active_balancers()
    }

    fn discovery_client(&self) -> Arc<CompositeDiscoveryClient> {
        self.engine.discovery_client_handle()
    }
}

impl LifecycleControl for Gateway {
    fn shutdown_token(&self) -> CancellationToken {
        Gateway::shutdown_token(self)
    }

    fn shutdown(&self) {
        Gateway::shutdown(self);
    }

    fn fail(&self) {
        Gateway::fail(self);
    }
}

#[async_trait]
impl ControlPlaneRuntime for Gateway {
    async fn apply_dynamic(
        &self,
        config: Arc<RuntimeConfig>,
        local_revision: u64,
    ) -> anyhow::Result<()> {
        Gateway::apply_dynamic(self, config, local_revision).await
    }

    async fn apply_config_events(
        &self,
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
        local_revision: u64,
    ) {
        Gateway::apply_config_events(self, config, mask, discovery, local_revision).await;
    }

    async fn update_global_timeouts(&self, timeout: &TimeoutConfig) -> anyhow::Result<()> {
        Gateway::update_global_timeouts(self, timeout).await
    }

    async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        Gateway::replace_discovered_services(self, services).await
    }

    fn has_pending_dirty(&self) -> bool {
        Gateway::has_pending_dirty(self)
    }

    fn mark_ready(&self) {
        Gateway::mark_ready(self);
    }

    fn base_config(&self) -> Arc<RuntimeConfig> {
        self.engine.state.load().base_config.clone()
    }

    fn update_mcp_service_tools(&self, service_id: &str, pairs: Vec<ParsedToolPair>) -> bool {
        Gateway::update_mcp_service_tools(self, service_id, pairs)
    }
}
