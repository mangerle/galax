mod client;
mod fetch;
mod model;
#[cfg(test)]
mod tests;

pub use client::{KubernetesDiscoveryClient, KubernetesDiscoveryParams};
