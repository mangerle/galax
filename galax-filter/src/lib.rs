//! galax-filter 模块定义了过滤器的核心抽象，并提供了常见的网关过滤器工厂与实现。

pub mod traits;
pub mod impls;
pub mod factory;

pub use traits::{GatewayFilter, respond_short_circuit, FilterCreator};
pub use impls::{
    StripPrefixFilter, StripPrefixCreator,
    AddRequestHeaderFilter, AddRequestHeaderCreator,
    TokenAuthFilter, TokenAuthCreator,
    AddResponseHeaderFilter, AddResponseHeaderCreator,
};
pub use factory::{create_filter, FilterRegistry, get_registry};
