//! galax-plugin 模块定义了插件的核心抽象，并提供了常见的网关插件工厂与实现。

pub mod context;
pub mod factory;
pub mod impls;
pub mod traits;

pub use context::GatewayCtx;
pub use factory::{PluginRegistry, create_plugin, get_registry};
pub use impls::{
    ApiSignaturePlugin, CircuitBreakerPlugin, CorsPlugin, GrayReleasePlugin, HeaderPlugin,
    IPRestrictionPlugin, IpRestrictionPlugin, RateLimitPlugin, RedirectPlugin, RequestIdPlugin,
    RequestSizeLimitPlugin,
};

pub use traits::{GatewayPlugin, PluginAction, PluginCreator};
