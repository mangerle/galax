use super::builder::{
    build_compiled_route_registry, build_dynamic_routes, build_global_plugin_chain,
    collect_explicit_routes,
};
use super::*;
use crate::proxy::timeout::GlobalTimeouts;
use std::collections::HashMap;
use std::sync::Arc;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_lb::LoadBalancerRegistry;
use galax_model::{
    LbPolicy, McpServiceConfig, OpenapiConfig, OpenapiLocation, RuntimeConfig, ServiceConfig,
    ServiceName, UpstreamProtocol,
};
use galax_router::{PluginDefinition, Predicates, RouteDefinition};
use galax_runtime_api::RuntimeReadModel;

mod config;
mod discovery;
mod mcp;
mod proxy;
mod routing;
mod runtime;
mod scale;
