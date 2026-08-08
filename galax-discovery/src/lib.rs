//! galax-discovery 模块提供服务发现抽象、多源组合实现。

pub mod builder;
pub mod client;
pub mod composite_impl;
pub mod dns_impl;
pub mod eureka_impl;
pub mod nacos_impl;
pub mod static_impl;

pub use builder::build_discovery_client_from_config;
pub use client::{DiscoveryClient, SubscriptionToken};
pub use composite_impl::CompositeDiscoveryClient;
pub use dns_impl::DnsDiscoveryClient;
pub use eureka_impl::EurekaDiscoveryClient;
pub use galax_common::ServiceInstance;
pub use galax_common::nacos::build_nacos_client_props;
pub use nacos_impl::NacosDiscoveryClient;
pub use static_impl::StaticDiscoveryClient;
