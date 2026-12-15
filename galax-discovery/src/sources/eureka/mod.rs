mod backend;
mod client;
mod error;
mod fetch;
mod model;

#[cfg(test)]
mod tests;

pub use client::{EurekaDiscoveryClient, EurekaDiscoveryParams};
