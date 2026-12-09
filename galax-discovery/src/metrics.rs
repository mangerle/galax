use std::sync::LazyLock;

use prometheus::{IntCounter, IntGaugeVec, register_int_counter, register_int_gauge_vec};

/// 子发现源 watch 重连尝试累计次数。
pub(crate) static WATCH_RECONNECTS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_discovery_watch_reconnects_total",
        "服务发现子源 watch 重连尝试累计次数"
    )
    .expect("注册 galax_discovery_watch_reconnects_total 指标失败")
});

/// 子发现源 watch 重连失败累计次数。
pub(crate) static WATCH_RECONNECT_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_discovery_watch_reconnect_failures_total",
        "服务发现子源 watch 重连失败累计次数"
    )
    .expect("注册 galax_discovery_watch_reconnect_failures_total 指标失败")
});

/// 子发现源当前 watch 连接状态，1 表示已连接，0 表示已断开并等待重连。
pub(crate) static WATCH_CONNECTED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "galax_discovery_watch_connected",
        "服务发现子源 watch 连接状态(1=已连接,0=已断开)",
        &["source_id", "service_name"]
    )
    .expect("注册 galax_discovery_watch_connected 指标失败")
});
