//! Galax 插件 SPI 与稳定运行契约。
//!
//! 本 crate 只承载插件作者与网关运行时共享的类型、trait 和生命周期抽象，
//! 不包含具体内置插件实现，避免插件实现依赖反向污染网关核心契约。

pub mod body_collector;
pub mod context;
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
