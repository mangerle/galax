//! Galax 插件基础设施、SPI 契约与全部内置插件实现。

pub mod body_collector;
pub mod context;
pub mod factory;
pub mod impls;
pub mod meta;
pub mod peer_candidates;
pub mod plugin_error;
pub mod runtime;
pub mod traits;

pub use body_collector::{
    BodyBufferCollector, BodyCollectStep, BufferResult, SharedRequestBody,
    check_content_length_limit, is_json_content_type, is_no_body_method,
    is_non_identity_content_encoding, parse_content_length,
};
pub use context::{ClientIpDisplay, GrpcStatusState, PluginCtx};
pub use factory::{PluginRegistry, create_plugin, create_plugin_with_context, validate_plugin};
pub use impls::ResponseCachePool;
pub use meta::{PluginDescriptor, PluginMeta, all_plugin_metas};
pub use peer_candidates::{PeerCandidateIter, PeerCandidateSelection, PeerCandidates};
pub use plugin_error::{PluginError, PluginResult};
pub use runtime::{
    BodyBudgetCell, BodyMemoryBudget, BodyMemoryReservation, PluginBuildContext,
    ServiceEndpointResolver,
};
pub use traits::{
    AutoPluginCreator, CompiledPluginPipeline, GatewayPlugin, GatewayPluginWithConfig, HookOutput,
    PluginAction, PluginCreator, PluginErrorPolicy, PluginPhase, PluginPhases, ResponseBodyAction,
    ShortCircuitHeader, ShortCircuitHeaders, SlottedPlugin, parse_plugin_config,
};
