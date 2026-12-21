//! 增量配置编译计划推导、修订号判旧与预取辅助逻辑。

use std::collections::HashMap;

use galax_config::ChangeMask;
use galax_model::{HealthCheckConfig, LbPolicy, RuntimeConfig};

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
    pub(super) need_l4: bool,
    pub(super) need_grpc_transcode: bool,
    pub(super) global_plugins_unchanged: bool,
}

impl RebuildPlan {
    pub(super) const fn full() -> Self {
        Self {
            need_route: true,
            need_lb: true,
            need_tls: true,
            need_mcp: true,
            need_l4: true,
            need_grpc_transcode: true,
            global_plugins_unchanged: false,
        }
    }

    pub(super) fn from_mask(effective_mask: ChangeMask, global_plugins_unchanged: bool) -> Self {
        let is_full = effective_mask.contains(ChangeMask::FULL_RELOAD);
        Self {
            need_route: is_full
                || effective_mask.intersects(
                    ChangeMask::ROUTES
                        | ChangeMask::GLOBAL_PLUGINS
                        | ChangeMask::MCP
                        | ChangeMask::STATIC_SITES
                        | ChangeMask::GRPC_TRANSCODE,
                ),
            need_lb: is_full || effective_mask.contains(ChangeMask::SERVICES),
            need_tls: is_full || effective_mask.contains(ChangeMask::TLS),
            need_mcp: is_full || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES),
            need_l4: is_full || effective_mask.contains(ChangeMask::L4),
            need_grpc_transcode: is_full || effective_mask.contains(ChangeMask::GRPC_TRANSCODE),
            global_plugins_unchanged,
        }
    }

    pub(super) fn dimensions(self) -> Vec<&'static str> {
        let mut dims = Vec::with_capacity(6);
        if self.need_route {
            dims.push("路由树+插件缓存");
        }
        if self.need_tls {
            dims.push("TLS证书管理器");
        }
        if self.need_mcp {
            dims.push("MCP注册表");
        }
        if self.need_l4 {
            dims.push("L4透传快照");
        }
        if self.need_grpc_transcode {
            dims.push("gRPC转码注册表");
        }
        if self.need_lb {
            dims.push("LB策略+健康检查");
        }
        dims
    }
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

/// 判断当前有效变更维度是否需要预取 MCP OpenAPI。
///
/// 仅 MCP 配置本身变更或全量重载时才重新预取；`SERVICES` 维度只影响上游传输配置
/// （TLS/协议），直接复用既有 MCP 快照工具表并刷新上游映射，不触发远程拉取与本地重解析。
pub(super) fn should_prefetch_mcp(effective_mask: ChangeMask) -> bool {
    effective_mask.contains(ChangeMask::FULL_RELOAD) || effective_mask.contains(ChangeMask::MCP)
}
