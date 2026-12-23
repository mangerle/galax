//! Galax 领域模型、配置契约与零外部依赖纯工具集。
//!
//! 本 crate 承载可在多个领域模块间共享的纯类型、序列化契约、校验规则及通用字符串/原子纯工具，
//! 不包含运行时资源、网络客户端或进程级状态。

pub mod config;
pub mod discovery;
pub mod grpc_transcode;
pub mod l4;
pub mod logging;
pub mod mcp;
pub mod nacos;
pub mod plugin;
pub mod predicates;
pub mod redis;
pub mod retry;
pub mod route;
pub mod secret;
pub mod service;
pub mod static_site;
pub mod timeout;
pub mod tracing;
pub mod upstream;
pub mod url_util;

use std::sync::atomic::{AtomicUsize, Ordering};

/// 对原子计数器执行饱和减 1（不低于 0），并返回更新前的旧值。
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

pub use config::{
    CertificateConfig, ClientAuthMode, CompiledStaticRules, ConfigValidationError,
    ConfigValidationResult, DEFAULT_MCP_RESPONSE_BUFFER_LIMIT, DomainClientAuthConfig,
    DomainConfig, DynamicConfig, HttpsMode, McpGlobalConfig, McpServiceConfig,
    McpToolGovernanceConfig, McpToolRateLimitRule, McpToolRbacRule, OpenapiConfig, OpenapiLocation,
    RESERVED_STATIC_RESPONSE_HEADERS, RuntimeConfig, compile_static_site_rules,
    validate_certificate_entity, validate_discovery_source_entity, validate_discovery_sources,
    validate_domain_entity, validate_mcp_entity, validate_route_entity, validate_service_entity,
    validate_services, validate_static_site_entity, validate_static_sites,
};
pub use discovery::{DiscoveryConfig, IpVersion, ServiceInstance};
pub use galax_expr as expr;
pub use galax_expr::builtins as expr_builtins;
pub use galax_expr::{
    BoolExpr, ExprContext, ExprPhase, ExprSpec, MAX_EXPR_DEPTH, MAX_EXPR_LEN, ValueExpr,
    compile_bool_expr, compile_bool_expr_for_phase, compile_value_expr,
    compile_value_expr_for_phase, eval_bool, eval_value,
};
pub use grpc_transcode::{
    GrpcHttpBindingOverride, GrpcTranscodeServiceConfig, ProtoDescriptorSource,
};
pub use l4::{L4Protocol, L4RouteDefinition, ProxyProtocolVersion};
pub use mcp::{
    DEFAULT_PATH_PREFIX, McpUpstreamTarget, RESERVED_SERVICE_NAMES, SseEndpointMode,
    parse_mcp_upstream, strip_upstream_prefix,
};
pub use nacos::NacosClientSpec;
pub use plugin::PluginDefinition;
pub use predicates::{HeaderMatch, Predicates, RegexSpec, matches_wildcard_suffix};
pub use redis::{
    RedisConfig, RedisPoolConfig, RedisReconnectConfig, RedisTcpConfig, RedisTlsConfig,
    RedisTopologyConfig, parse_redis_host_port,
};
pub use retry::RetryConfig;
pub use route::{RouteDefinition, static_alias_prefix_segments};
pub use secret::SecretString;
pub use service::{
    HealthCheckConfig, HealthCheckType, LbPolicy, ServiceConfig, ServiceName, ServiceNameError,
    UpstreamTlsConfig,
};
pub use static_site::{PrecompressedEncoding, StaticCacheRule, StaticMountMode, StaticSiteConfig};
pub use timeout::{TcpKeepaliveConfig, TimeoutConfig};
pub use tracing::TracingConfig;
pub use upstream::{UpstreamProtocol, UpstreamTarget};
