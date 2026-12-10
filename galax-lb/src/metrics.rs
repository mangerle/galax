//! 负载均衡实例级 Prometheus 指标。
//!
//! 指标注册表随 [`crate::LoadBalancerRegistry`] 创建，每个网关实例独立计数，
//! 不再依赖进程级静态 registry。

use prometheus::{
    IntCounter, IntGaugeVec, Registry, register_int_counter_with_registry,
    register_int_gauge_vec_with_registry,
};

/// 单个负载均衡注册表的指标集合。
pub struct LoadBalancerMetrics {
    pub(crate) registry: Registry,
    pub(crate) hc_failures: IntCounter,
    pub(crate) hc_recoveries: IntCounter,
    pub(crate) watch_reconnects: IntCounter,
    pub(crate) watch_reconnect_failures: IntCounter,
    pub(crate) watch_connected: IntGaugeVec,
}

impl Default for LoadBalancerMetrics {
    fn default() -> Self {
        Self::new().unwrap_or_else(|error| panic!("内置负载均衡指标定义非法: {error}"))
    }
}

impl LoadBalancerMetrics {
    /// 创建独立的负载均衡指标注册表。
    ///
    /// # Errors
    /// 指标定义非法或出现重名时返回 Prometheus 注册错误。
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let hc_failures = register_int_counter_with_registry!(
            "galax_hc_failures_total",
            "健康检查失败次数(实例标记为不健康)",
            &registry
        )?;
        let hc_recoveries = register_int_counter_with_registry!(
            "galax_hc_recoveries_total",
            "健康检查恢复次数(实例恢复健康)",
            &registry
        )?;
        let watch_reconnects = register_int_counter_with_registry!(
            "galax_lb_instance_watch_reconnects_total",
            "负载均衡实例订阅重连尝试累计次数",
            &registry
        )?;
        let watch_reconnect_failures = register_int_counter_with_registry!(
            "galax_lb_instance_watch_reconnect_failures_total",
            "负载均衡实例订阅重连失败累计次数",
            &registry
        )?;
        let watch_connected = register_int_gauge_vec_with_registry!(
            "galax_lb_instance_watch_connected",
            "负载均衡服务实例 watch 连接状态(1=已连接,0=已断开)",
            &["service"],
            &registry
        )?;
        Ok(Self {
            registry,
            hc_failures,
            hc_recoveries,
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
