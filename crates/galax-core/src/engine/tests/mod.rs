use super::builder::{
    DynamicRoutesParams, PluginCacheStaged, PolicySlotTable, RouteBuildContext,
    build_compiled_route_registry, build_dynamic_routes, build_global_plugin_chain,
    build_mcp_catchall_route, collect_active_plugin_keys_from_config,
};
use super::*;
use std::collections::HashMap;
use std::sync::Arc;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{
    DiscoveryConfig, LbPolicy, McpServiceConfig, OpenapiConfig, OpenapiLocation, PluginDefinition,
    Predicates, RouteDefinition, RuntimeConfig, ServiceConfig, ServiceName, UpstreamProtocol,
};
use galax_router::RouteRegistry;

mod config;
mod discovery;
mod mcp;
mod proxy;
mod routing;
mod runtime;
mod scale;
