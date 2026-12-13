//! galax-plugin 提供内置插件工厂与实现，稳定 SPI 由 galax-plugin-api 承载。

pub use galax_plugin_api::{
    BodyBudgetCell, BodyBufferCollector, BodyMemoryBudget, BufferResult, ClientIpDisplay,
    CompiledPluginPipeline, GatewayPlugin, GatewayPluginWithConfig, GrpcStatusState, HookOutput,
    PeerCandidateIter, PeerCandidateSelection, PeerCandidates, PluginAction, PluginBuildContext,
    PluginCreator, PluginCtx, PluginDescriptor, PluginError, PluginErrorPolicy, PluginMeta,
    PluginPhase, PluginPhases, PluginResult, ResponseBodyAction, ServiceEndpointResolver,
    ShortCircuitHeaders, SlottedPlugin, all_plugin_metas, parse_plugin_config, register_plugin,
};
pub use galax_plugin_api::{
    body_collector, context, meta, peer_candidates, plugin_error, runtime, traits,
};

pub mod factory;
pub mod impls;

pub use factory::{PluginRegistry, create_plugin, create_plugin_with_context, validate_plugin};
pub use impls::ResponseCachePool;
