//! 引擎代际快照构建与编译子系统。
//!
//! 按职责拆分为策略槽位表（[`policy_slots`]）、插件实例缓存（[`plugin_cache`]）、
//! 协议合成路由生成器（[`protocol_routes`]）、路由表编译器（[`route_compiler`]）
//! 与快照构建编排器（[`state`]）。

mod plugin_cache;
mod policy_slots;
mod protocol_routes;
mod route_compiler;
mod route_fingerprint;
mod state;

/// 锁外预取的远程 OpenAPI 解析结果：`service_id -> 解析结果`。
pub(crate) type PrefetchedOpenapi = galax_mcp::openapi::PrefetchedOpenapi;

pub use plugin_cache::PluginChain;
#[cfg(test)]
pub(crate) use plugin_cache::collect_active_plugin_keys_from_config;
pub(crate) use plugin_cache::{
    PluginCacheGcPlan, PluginCacheStaged, PluginInstanceCache, build_global_plugin_chain,
};
pub(crate) use policy_slots::PolicySlotTable;
#[cfg(test)]
pub(crate) use protocol_routes::build_mcp_catchall_route;
pub(crate) use route_compiler::{
    DynamicRoutesParams, RouteBuildContext, build_compiled_route_registry, build_dynamic_routes,
    collect_explicit_lb_services,
};
pub(crate) use state::{
    CompiledGeneration, FullBuildParams, SelectiveRebuildParams, build_timeout_update_patch,
    try_build_state, try_rebuild_state_selective,
};
