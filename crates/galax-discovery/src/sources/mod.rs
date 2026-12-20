mod composite;
mod dns;
mod eureka;
mod kubernetes;
mod nacos;
mod static_config;

pub use composite::CompositeDiscoveryClient;
pub use dns::{DnsDiscoveryClient, DnsDiscoveryParams};
pub use eureka::{EurekaDiscoveryClient, EurekaDiscoveryParams};
pub use kubernetes::{KubernetesDiscoveryClient, KubernetesDiscoveryParams};
pub use nacos::{NacosDiscoveryClient, NacosDiscoveryParams, build_nacos_client_props};
pub use static_config::StaticDiscoveryClient;
