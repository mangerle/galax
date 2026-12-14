use axum::extract::State;
use std::sync::Arc;

use super::common::*;
use crate::models::{
    PluginShortCircuitMetric, RequestDurationMetric, RequestMetric, SystemMetrics,
    UpstreamErrorMetric,
};
use crate::service::AppState;

fn get_label(m: &prometheus::proto::Metric, key: &str) -> String {
    m.get_label()
        .iter()
        .find(|l| l.get_name() == key)
        .map(|l| l.get_value().to_string())
        .unwrap_or_default()
}

fn get_gauge_i64(m: &prometheus::proto::Metric) -> i64 {
    m.get_gauge().get_value() as i64
}

fn get_gauge_u64(m: &prometheus::proto::Metric) -> u64 {
    m.get_gauge().get_value() as u64
}

fn get_counter_u64(m: &prometheus::proto::Metric) -> u64 {
    m.get_counter().get_value() as u64
}

fn parse_request_metric(m: &prometheus::proto::Metric) -> RequestMetric {
    RequestMetric {
        route: get_label(m, "route"),
        method: get_label(m, "method"),
        status: get_label(m, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_upstream_error_metric(m: &prometheus::proto::Metric) -> UpstreamErrorMetric {
    UpstreamErrorMetric {
        route: get_label(m, "route"),
        error_type: get_label(m, "error_type"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_plugin_short_circuit_metric(m: &prometheus::proto::Metric) -> PluginShortCircuitMetric {
    PluginShortCircuitMetric {
        route: get_label(m, "route"),
        plugin: get_label(m, "plugin"),
        status: get_label(m, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_request_duration_metric(m: &prometheus::proto::Metric) -> RequestDurationMetric {
    let route = get_label(m, "route");
    let method = get_label(m, "method");
    let hist = m.get_histogram();
    let count = hist.get_sample_count();
    let sum = hist.get_sample_sum();
    let avg_duration_ms = if count > 0 {
        (sum / count as f64) * 1000.0
    } else {
        0.0
    };
    RequestDurationMetric {
        route,
        method,
        count,
        sum,
        avg_duration_ms,
    }
}

pub async fn metrics_handler(State(state): State<Arc<AppState>>) -> ApiResult<SystemMetrics> {
    let mut metric_families = prometheus::gather();
    metric_families.extend(state.runtime.metric_families());
    metric_families.extend(state.config_store.metric_families());
    metric_families.extend(state.metrics.gather());

    let mut active_requests = 0;
    let mut ws_active_connections = 0;
    let mut routes_count = 0;
    let mut config_rebuild_failures = 0;
    let mut route_match_failures = 0;
    let mut auth_fail_closed_total = 0;
    let mut requests_total = Vec::new();
    let mut upstream_errors = Vec::new();
    let mut plugin_short_circuits = Vec::new();
    let mut request_duration = Vec::new();
    let mut cpu_seconds_total = 0.0;
    let mut memory_resident_bytes = 0;
    let mut memory_virtual_bytes = 0;
    let mut open_fds = 0;
    let mut max_fds = 0;

    for mf in metric_families {
        let name = mf.get_name();
        for m in mf.get_metric() {
            match name {
                "galax_active_requests" => {
                    active_requests = get_gauge_i64(m);
                }
                "galax_ws_active_connections" => {
                    ws_active_connections = get_gauge_i64(m);
                }
                "galax_routes_count" => {
                    routes_count = get_gauge_i64(m);
                }
                "galax_config_rebuild_failures" => {
                    config_rebuild_failures = get_counter_u64(m);
                }
                "galax_route_match_failures_total" => {
                    route_match_failures = get_counter_u64(m);
                }
                "galax_console_auth_fail_closed_total" => {
                    auth_fail_closed_total = get_counter_u64(m);
                }
                "process_cpu_seconds_total" => {
                    // Linux ProcessCollector 导出 Counter，非 Linux sysinfo 导出 Gauge，
                    // 兼容两种原型字段以避免跨平台永远读出 0.0。
                    cpu_seconds_total = if m.has_counter() {
                        m.get_counter().get_value()
                    } else {
                        m.get_gauge().get_value()
                    };
                }
                "process_resident_memory_bytes" => {
                    memory_resident_bytes = get_gauge_u64(m);
                }
                "process_virtual_memory_bytes" => {
                    memory_virtual_bytes = get_gauge_u64(m);
                }
                "process_open_fds" => {
                    open_fds = get_gauge_u64(m);
                }
                "process_max_fds" => {
                    max_fds = get_gauge_u64(m);
                }
                "galax_requests_total" => {
                    requests_total.push(parse_request_metric(m));
                }
                "galax_upstream_errors_total" => {
                    upstream_errors.push(parse_upstream_error_metric(m));
                }
                "galax_plugin_short_circuits_total" => {
                    plugin_short_circuits.push(parse_plugin_short_circuit_metric(m));
                }
                "galax_request_duration_seconds" => {
                    request_duration.push(parse_request_duration_metric(m));
                }
                _ => {}
            }
        }
    }

    let metrics = SystemMetrics {
        active_requests,
        ws_active_connections,
        routes_count,
        config_rebuild_failures,
        route_match_failures,
        auth_fail_closed_total,
        requests_total,
        upstream_errors,
        plugin_short_circuits,
        request_duration,
        cpu_seconds_total,
        memory_resident_bytes,
        memory_virtual_bytes,
        open_fds,
        max_fds,
    };

    ok_json(metrics)
}
