//! 服务发现实例级 Prometheus 指标。
//!
//! 指标注册表随复合发现客户端创建，每个网关实例独立计数，支持同进程多实例隔离。

use prometheus::{
    IntCounter, IntGaugeVec, Registry, register_int_counter_with_registry,
    register_int_gauge_vec_with_registry,
};

/// 单个复合发现客户端的指标集合。
pub struct DiscoveryMetrics {
    pub(crate) registry: Registry,
    pub(crate) watch_reconnects: IntCounter,
    pub(crate) watch_reconnect_failures: IntCounter,
    pub(crate) watch_connected: IntGaugeVec,
}

impl Default for DiscoveryMetrics {
    fn default() -> Self {
        Self::new().unwrap_or_else(|error| panic!("内置服务发现指标定义非法: {error}"))
    }
}

impl DiscoveryMetrics {
    /// 创建独立的服务发现指标注册表。
    ///
    /// # Errors
    /// 指标定义非法或出现重名时返回 Prometheus 注册错误。
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let watch_reconnects = register_int_counter_with_registry!(
            "galax_discovery_watch_reconnects_total",
            "服务发现子源 watch 重连尝试累计次数",
            &registry
        )?;
        let watch_reconnect_failures = register_int_counter_with_registry!(
            "galax_discovery_watch_reconnect_failures_total",
            "服务发现子源 watch 重连失败累计次数",
            &registry
        )?;
        let watch_connected = register_int_gauge_vec_with_registry!(
            "galax_discovery_watch_connected",
            "服务发现子源 watch 连接状态(1=已连接,0=已断开)",
            &["source_id", "service_name"],
            &registry
        )?;
        Ok(Self {
            registry,
            watch_reconnects,
            watch_reconnect_failures,
            watch_connected,
        })
    }

    /// 返回本实例注册表快照。
    pub fn gather(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.registry.gather()
    }
}
