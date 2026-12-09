pub mod builder;
pub mod client;
pub mod composite;
pub mod dns_impl;
pub mod error;
pub mod eureka;
mod hub;
pub mod nacos_impl;
pub mod static_impl;

pub use builder::build_discovery_client_from_config;
pub use client::{DiscoveryClient, InstanceSnapshot};
pub use composite::CompositeDiscoveryClient;
pub use dns_impl::{DnsDiscoveryClient, DnsDiscoveryParams};
pub use error::DiscoveryError;
pub use eureka::{EurekaDiscoveryClient, EurekaDiscoveryParams};
pub use galax_common::ServiceInstance;
pub use nacos_impl::{NacosDiscoveryClient, NacosDiscoveryParams, build_nacos_client_props};
pub use static_impl::StaticDiscoveryClient;
