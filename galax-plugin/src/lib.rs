//! galax-plugin 模块定义了插件的核心抽象，并提供了常见的网关插件工厂与实现。

pub mod body_collector;
pub mod context;
pub mod factory;
pub mod impls;
pub mod meta;
pub mod runtime;
pub mod traits;

pub use body_collector::{BodyBufferCollector, BufferResult};
pub use context::{GrpcStatusState, PluginCtx};
pub use factory::{PluginRegistry, create_plugin, validate_plugin};
pub use impls::{
    ApiSignaturePlugin, BodySizeLimitPlugin, CircuitBreakerPlugin, CorsPlugin, HeaderPlugin,
    IpRestrictionPlugin, JwtPlugin, RateLimitPlugin, RedirectPlugin, RequestIdPlugin,
    TrafficRoutingPlugin,
};
pub use meta::{PluginDescriptor, PluginMeta, all_plugin_metas};
pub use runtime::{
    BodyMemoryBudget, ServiceEndpointResolver, register_service_resolver, resolve_service_endpoint,
};

pub use traits::{
    CompiledPluginPipeline, GatewayPlugin, HookOutput, PeerCandidates, PluginAction, PluginCreator,
    PluginPhases, SlottedPlugin,
};
