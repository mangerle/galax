//! galax-plugin 模块定义了插件的核心抽象，并提供了常见的网关插件工厂与实现。

pub mod body_collector;
pub mod context;
pub mod factory;
pub mod impls;
pub mod meta;
pub mod runtime;
pub mod traits;

pub use body_collector::{BodyBufferCollector, BufferResult};
pub use context::{ClientIpDisplay, GrpcStatusState, PluginCtx};
pub use factory::{PluginRegistry, create_plugin, create_plugin_with_context, validate_plugin};
pub use impls::{
    ApiSignaturePlugin, BodySizeLimitPlugin, CircuitBreakerPlugin, CorsPlugin, HeaderPlugin,
    IpRestrictionPlugin, JwtPlugin, RateLimitPlugin, RedirectPlugin, RequestIdPlugin,
    TrafficRoutingPlugin,
};
pub use meta::{PluginDescriptor, PluginMeta, all_plugin_metas};
pub use runtime::{BodyMemoryBudget, PluginBuildContext, ServiceEndpointResolver};

pub use traits::{
    CompiledPluginPipeline, GatewayPlugin, HookOutput, PeerCandidateSelection, PeerCandidates,
    PluginAction, PluginCreator, PluginError, PluginPhases, PluginResult, SlottedPlugin,
};
