//! 健康检查运行时指标。
//!
//! 指标随健康检查逻辑就近定义在本 crate--`galax-lb` 不能反向依赖 `galax-core`,
//! 而状态变更是本 crate 内 `ServiceLoadBalancer::run_health_check` 的职责。
//! prometheus 全局 registry 跨 crate 共享(版本已与 `galax-core` 对齐),
//! 此处注册的指标仍可被管理端点 `prometheus::gather()` 统一收集。

use lazy_static::lazy_static;
use prometheus::{IntCounter, register_int_counter};

lazy_static! {
    /// 健康检查失败次数累计(实例变为不健康)。
    pub(crate) static ref HC_FAILURES: IntCounter = register_int_counter!(
        "galax_hc_failures_total",
        "健康检查失败次数(实例标记为不健康)"
    )
    .expect("注册 galax_hc_failures_total 指标失败");

    /// 健康检查恢复次数累计(实例恢复健康)。
    pub(crate) static ref HC_RECOVERIES: IntCounter = register_int_counter!(
        "galax_hc_recoveries_total",
        "健康检查恢复次数(实例标记为健康)"
    )
    .expect("注册 galax_hc_recoveries_total 指标失败");
}
