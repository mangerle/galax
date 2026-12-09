pub mod client;
pub mod model;

#[cfg(test)]
mod tests;

pub use client::{EurekaDiscoveryClient, EurekaDiscoveryParams};
