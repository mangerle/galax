//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。

mod control;
mod engine;
mod error;
mod fs_capabilities;
mod grpc_transcode;
mod grpc_web;
pub mod l4;
mod mcp;
mod observability;
mod proxy;
pub mod redis;
mod resources;
mod static_site;
mod tap;
mod tls;

pub(crate) use observability::{
    metrics, otlp_exporter, route_metrics, sharded_metrics, tracing_ctx,
};

pub use control::{
    ControlPlaneConfig, ControlPlaneService, LogLevelUpdater, ManagedBackgroundTask,
};
pub use engine::{Gateway, LifecycleState, ProxyEngine};
pub use error::{GatewayErrorResponse, respond_short_circuit};
pub use l4::{L4InboundProxyProtocol, L4ProxyApp, L4Snapshot};
pub use proxy::ProxyCtx;
pub use proxy::path::rewrite_path;
pub use proxy::set_access_log_query_policy;
pub use redis::RedisBackend;
pub use tap::{TapHub, TapSubscription};
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};
