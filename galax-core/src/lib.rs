//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。

pub mod engine;
pub mod error;
pub mod mcp;
pub mod metrics;
pub mod proxy;
pub mod tls;

pub use engine::{ControlPlane, Gateway, LifecycleState, ProxyEngine, run_mcp_refresh_loop};
pub use error::{GatewayErrorResponse, respond_short_circuit};
pub use proxy::ProxyCtx;
pub use proxy::path::rewrite_path;
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};
