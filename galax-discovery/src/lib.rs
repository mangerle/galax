//! galax-discovery 模块提供服务发现抽象、多源组合实现。

pub mod client;
pub mod composite_impl;
pub mod instance;
pub mod nacos_impl;
pub mod static_impl;

pub use client::DiscoveryClient;
pub use composite_impl::CompositeDiscoveryClient;
pub use instance::ServiceInstance;
pub use nacos_impl::NacosDiscoveryClient;
pub use nacos_impl::build_nacos_client_props;
pub use static_impl::StaticDiscoveryClient;
