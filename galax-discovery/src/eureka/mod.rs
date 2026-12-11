pub mod client;
mod fetch;
pub mod model;

#[cfg(test)]
mod tests;

pub use client::{EurekaDiscoveryClient, EurekaDiscoveryParams};
