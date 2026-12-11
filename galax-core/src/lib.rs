//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。

mod engine;
mod error;
mod mcp;
mod metrics;
mod proxy;
mod resources;
mod tls;

pub use engine::{Gateway, LifecycleState, ProxyEngine};
pub use error::{GatewayErrorResponse, respond_short_circuit};
pub use proxy::ProxyCtx;
pub use proxy::logging::set_access_log_query_policy;
pub use proxy::path::rewrite_path;
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};
