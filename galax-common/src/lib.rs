pub mod config;
pub mod discovery;
pub mod mcp;
pub mod nacos;
pub mod plugin;
pub mod predicates;
pub mod route;
pub mod secret;
pub mod service;
pub mod timeout;
pub mod upstream;
pub mod url_util;

use std::sync::atomic::{AtomicUsize, Ordering};

pub use config::{
    AdminConfig, CertificateConfig, ConfigValidationError, DEFAULT_MCP_RESPONSE_BUFFER_LIMIT,
    DomainConfig, DynamicConfig, HttpsMode, McpGlobalConfig, McpServiceConfig, OpenapiConfig,
    OpenapiLocation, RuntimeConfig, UserDefinition, UserRole, is_valid_username,
    validate_certificate_entity, validate_discovery_source_entity, validate_domain_entity,
    validate_mcp_entity, validate_route_entity, validate_service_entity, validate_services,
};
pub use discovery::{DiscoveryConfig, IpVersion, ServiceInstance};
pub use mcp::{
    DEFAULT_PATH_PREFIX, RESERVED_SERVICE_NAMES, SseEndpointMode, strip_upstream_prefix,
};
pub use plugin::PluginDefinition;
pub use predicates::{HeaderMatch, Predicates, RegexSpec, matches_wildcard_suffix};
pub use route::RouteDefinition;
pub use secret::SecretString;
pub use service::{
    HealthCheckConfig, HealthCheckType, LbPolicy, ServiceConfig, ServiceName, ServiceNameError,
};
pub use timeout::{TcpKeepaliveConfig, TimeoutConfig};
pub use upstream::{UpstreamProtocol, UpstreamTarget};

/// 对原子计数器执行饱和减 1（不低于 0），并返回更新前的旧值。
///
/// 基于 `compare_exchange_weak` 实现，同时兼容 MSRV 1.85.0 与新版工具链
/// （规避 `fetch_update` 弃用警告与 `try_update` 的 MSRV 冲突）。
pub fn atomic_saturating_dec(atom: &AtomicUsize, order: Ordering) -> usize {
    let mut curr = atom.load(Ordering::Relaxed);
    loop {
        if curr == 0 {
            return 0;
        }
        match atom.compare_exchange_weak(curr, curr - 1, order, Ordering::Relaxed) {
            Ok(prev) => return prev,
            Err(next) => curr = next,
        }
    }
}
