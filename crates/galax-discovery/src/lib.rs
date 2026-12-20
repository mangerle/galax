mod builder;
mod client;
mod core;
mod error;
mod metrics;
mod sources;

pub use builder::build_discovery_client_from_config;
pub use client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
pub use error::{DiscoveryError, DiscoveryErrorKind, DiscoveryResult};
pub use galax_model::ServiceInstance;
pub use metrics::DiscoveryMetrics;
pub use sources::{
    CompositeDiscoveryClient, DnsDiscoveryClient, DnsDiscoveryParams, EurekaDiscoveryClient,
    EurekaDiscoveryParams, KubernetesDiscoveryClient, KubernetesDiscoveryParams,
    NacosDiscoveryClient, NacosDiscoveryParams, StaticDiscoveryClient, build_nacos_client_props,
};
