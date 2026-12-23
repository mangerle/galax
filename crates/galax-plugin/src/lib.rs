//! Galax 内置插件基础设施、内部插件契约与全部内置插件实现。
//!
//! # 定位与稳定性边界
//! 本 crate 当前服务于**编译期链接的内置插件集合**：插件通过 `inventory` 在构建期注册，
//! 展示元数据与配置校验统一由 `galax-plugin-schema` 持有，运行期状态槽位为 crate 内闭集枚举，
//! 插件钩子直接对接 Pingora 类型。
//!
//! [`GatewayPlugin`]、[`PluginCtx`] 等公开类型仅作为网关内核与内置插件之间的内部契约，
//! 不是对外稳定 SPI，也不承诺向后兼容；外部扩展能力将通过不依赖 Pingora 的独立领域协议层
//! 另行设计。第三方代码不应直接把本 crate 的 trait 当作插件扩展接口实现。

pub mod body_collector;
pub mod context;
pub mod factory;
pub mod gm;
pub mod headers;
pub mod impls;
pub mod meta;
pub mod peer_candidates;
pub mod plugin_error;
pub mod redis;
pub mod runtime;
pub mod traits;

pub use body_collector::{
    BodyBufferCollector, BodyCollectStep, BufferResult, SharedRequestBody,
    check_content_length_limit, is_json_content_type, is_json_media_type,
    is_non_identity_content_encoding, parse_content_length,
};
pub use context::{
    ClientCertInfo, ClientIpDisplay, PluginCtx, PluginState, RequestCoreView, RequestIdView,
    RequestInfo, UpstreamHeaderDirectives, UpstreamInfo,
};
pub use factory::{PluginRegistry, create_plugin, create_plugin_with_context, validate_plugin};
pub use impls::ResponseCachePool;
pub use meta::{PluginDescriptor, PluginMeta, all_plugin_metas};
pub use peer_candidates::{PeerCandidateIter, PeerCandidateSelection, PeerCandidates};
pub use plugin_error::{PluginError, PluginResult};
pub use redis::{RedisError, RedisFuture, RedisRateLimitReply, RedisScript, RedisService};
pub use runtime::{
    BodyMemoryBudget, BodyMemoryReservation, PluginBuildContext, ServiceEndpointResolver,
};
pub use traits::{
    AutoPluginCreator, CompiledPluginPipeline, GatewayPlugin, GatewayPluginWithConfig, HookOutput,
    PluginAction, PluginCreator, PluginErrorPolicy, PluginPhase, PluginPhases,
    PluginPipelineLayout, ResponseBodyAction, ShortCircuitHeader, ShortCircuitHeaders,
    parse_plugin_config,
};
