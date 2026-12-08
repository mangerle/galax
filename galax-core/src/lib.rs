//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。

pub mod engine;
pub mod error;
pub mod mcp;
pub mod metrics;
pub mod proxy;
pub mod tls;

pub use engine::{ControlPlane, Gateway, ProxyEngine, build_plugin_cache, run_mcp_refresh_loop};
pub use error::{GatewayErrorResponse, respond_short_circuit};
pub use galax_plugin::GatewayCtx;
pub use proxy::timeout::rewrite_path;
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};
