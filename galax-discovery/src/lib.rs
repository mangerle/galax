//! galax-discovery 模块提供服务发现抽象、多源组合实现。

pub mod instance;
pub mod client;
pub mod static_impl;
pub mod nacos_impl;
pub mod composite_impl;

pub use instance::ServiceInstance;
pub use client::DiscoveryClient;
pub use static_impl::StaticDiscoveryClient;
pub use nacos_impl::NacosDiscoveryClient;
pub use nacos_impl::build_nacos_client_props;
pub use composite_impl::CompositeDiscoveryClient;
