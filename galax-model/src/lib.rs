//! Galax 领域模型与配置契约。
//!
//! 本 crate 只承载可在多个领域模块间共享的纯类型、序列化契约和校验规则，不包含运行时
//! 资源、网络客户端或进程级状态。运行时工具保持在 `galax-common`，避免领域模型反向依赖
//! 基础设施实现。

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

pub use config::{
    AdminConfig, CertificateConfig, ConfigValidationError, ConfigValidationResult,
    DEFAULT_MCP_RESPONSE_BUFFER_LIMIT, DomainConfig, DynamicConfig, HttpsMode, McpGlobalConfig,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, RuntimeConfig, UserDefinition, UserRole,
    is_valid_username, validate_certificate_entity, validate_discovery_source_entity,
    validate_domain_entity, validate_mcp_entity, validate_route_entity, validate_service_entity,
    validate_services,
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
