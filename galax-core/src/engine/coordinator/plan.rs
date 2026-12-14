//! 增量配置编译计划推导、修订号判旧与锁外预取辅助逻辑。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{HealthCheckConfig, LbPolicy, RuntimeConfig, ServiceName};

use super::super::GatewayGeneration;

pub(super) type LbConfigMaps = (
    HashMap<String, LbPolicy>,
    HashMap<String, Option<HealthCheckConfig>>,
);

/// 各维度的选择性重建开关计划（由 `ChangeMask` 一次性推导，贯穿编译、提交与日志收尾）。
#[derive(Clone, Copy)]
pub(super) struct RebuildPlan {
    pub(super) need_route: bool,
    pub(super) need_lb: bool,
    pub(super) need_tls: bool,
    pub(super) need_mcp: bool,
    pub(super) global_plugins_unchanged: bool,
}

impl RebuildPlan {
    pub(super) const fn full() -> Self {
        Self {
            need_route: true,
            need_lb: true,
            need_tls: true,
            need_mcp: true,
            global_plugins_unchanged: false,
        }
    }

    pub(super) fn from_mask(effective_mask: ChangeMask, global_plugins_unchanged: bool) -> Self {
        let is_full = effective_mask.contains(ChangeMask::FULL_RELOAD);
        Self {
            need_route: is_full
                || effective_mask
                    .intersects(ChangeMask::ROUTES | ChangeMask::GLOBAL_PLUGINS | ChangeMask::MCP),
            need_lb: is_full || effective_mask.contains(ChangeMask::SERVICES),
            need_tls: is_full || effective_mask.contains(ChangeMask::TLS),
            need_mcp: is_full || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES),
            global_plugins_unchanged,
        }
    }

    pub(super) fn dimensions(self) -> Vec<&'static str> {
        let mut dims = Vec::with_capacity(4);
        if self.need_route {
            dims.push("路由树+插件缓存");
        }
        if self.need_tls {
            dims.push("TLS证书管理器");
        }
        if self.need_mcp {
            dims.push("MCP注册表");
        }
        if self.need_lb {
            dims.push("LB策略+健康检查");
        }
        dims
    }
}

/// 增量应用上下文（在预检、编译、锁内提交与锁外收尾之间单一传递）。
pub(super) struct IncrementalApplyCtx {
    pub(super) config: Arc<RuntimeConfig>,
    pub(super) mask: ChangeMask,
    pub(super) discovery: DiscoveryDiff,
    pub(super) local_revision: u64,
    pub(super) effective_mask: ChangeMask,
    pub(super) discovered: Arc<HashSet<ServiceName>>,
    pub(super) prev: Arc<GatewayGeneration>,
    pub(super) plan: RebuildPlan,
    pub(super) is_full_reload: bool,
}

/// 从动态配置中提取服务级负载均衡策略与健康检查配置映射。
pub(super) fn extract_lb_configs(config: &RuntimeConfig) -> LbConfigMaps {
    let mut policies = HashMap::with_capacity(config.services.len());
    let mut health_checks = HashMap::with_capacity(config.services.len());
    for (k, v) in &config.services {
        policies.insert(k.clone(), v.lb_policy);
        health_checks.insert(k.clone(), v.health_check.clone());
    }
    (policies, health_checks)
}

/// 判断事件是否因晚到或重复而应直接丢弃。
pub(super) fn local_revision_is_stale(
    local_revision: u64,
    current: u64,
    pending_dirty: ChangeMask,
) -> bool {
    local_revision != 0
        && (local_revision < current || (local_revision == current && pending_dirty.is_empty()))
}

/// 判断当前有效变更维度是否需要预取远程 OpenAPI。
///
/// 当仅 `SERVICES` 变更且当前未启用任何 MCP 服务时跳过远程预取，避免无 MCP 场景下的无效网络开销。
pub(super) fn should_prefetch_mcp(config: &RuntimeConfig, effective_mask: ChangeMask) -> bool {
    if effective_mask.contains(ChangeMask::FULL_RELOAD) || effective_mask.contains(ChangeMask::MCP)
    {
        return true;
    }
    effective_mask.contains(ChangeMask::SERVICES)
        && config.mcp_services.iter().any(|svc| svc.enabled)
}

/// 记录提交后仍需进行的发现同步维度。
pub(super) fn update_pending_discovery_mask(
    pending: &parking_lot::Mutex<ChangeMask>,
    needs_full_discovery_sync: bool,
    discovery: &DiscoveryDiff,
) {
    let mut dirty = pending.lock();
    if needs_full_discovery_sync || !discovery.is_empty() {
        *dirty = ChangeMask::DISCOVERY;
    } else {
        *dirty = ChangeMask::EMPTY;
    }
}
