//! galax-plugin 模块定义了插件的核心抽象，并提供了常见的网关插件工厂与实现。

pub mod traits;
pub mod impls;
pub mod factory;

pub use traits::{GatewayPlugin, respond_short_circuit, PluginCreator};
pub use impls::{
    AddRequestHeaderPlugin,
    TokenAuthPlugin,
    AddResponseHeaderPlugin,
    RemoveRequestHeaderPlugin,
    RemoveResponseHeaderPlugin,
    SetRequestHeaderPlugin,
    SetResponseHeaderPlugin,
    GrayReleasePlugin,
};
pub use factory::{create_plugin, PluginRegistry, get_registry};
