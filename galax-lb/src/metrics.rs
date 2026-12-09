//! 健康检查运行时指标。
//!
//! 指标随健康检查逻辑就近定义在本 crate--`galax-lb` 不能反向依赖 `galax-core`,
//! 而状态变更是本 crate 内 `ServiceLoadBalancer::run_health_check` 的职责。
//! prometheus 全局 registry 跨 crate 共享(版本已与 `galax-core` 对齐),
//! 此处注册的指标仍可被管理端点 `prometheus::gather()` 统一收集。

use std::sync::LazyLock;

use prometheus::{IntCounter, IntGaugeVec, register_int_counter, register_int_gauge_vec};

/// 健康检查失败次数累计(实例变为不健康)。
pub(crate) static HC_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_hc_failures_total",
        "健康检查失败次数(实例标记为不健康)"
    )
    .expect("注册 galax_hc_failures_total 指标失败")
});

/// 健康检查恢复次数累计(实例恢复健康)。
pub(crate) static HC_RECOVERIES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_hc_recoveries_total",
        "健康检查恢复次数(实例标记为健康)"
    )
    .expect("注册 galax_hc_recoveries_total 指标失败")
});

/// 实例订阅重连尝试累计次数。
pub(crate) static WATCH_RECONNECTS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_lb_instance_watch_reconnects_total",
        "负载均衡实例订阅重连尝试累计次数"
    )
    .expect("注册 galax_lb_instance_watch_reconnects_total 指标失败")
});

/// 实例订阅重连失败累计次数。
pub(crate) static WATCH_RECONNECT_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_lb_instance_watch_reconnect_failures_total",
        "负载均衡实例订阅重连失败累计次数"
    )
    .expect("注册 galax_lb_instance_watch_reconnect_failures_total 指标失败")
});

/// 服务实例 watch 连接状态。
pub(crate) static WATCH_CONNECTED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "galax_lb_instance_watch_connected",
        "负载均衡服务实例 watch 连接状态(1=已连接,0=已断开)",
        &["service"]
    )
    .expect("注册 galax_lb_instance_watch_connected 指标失败")
});
