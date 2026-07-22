use axum::{Json, response::IntoResponse};

use crate::models::{
    PluginShortCircuitMetric, RequestDurationMetric, RequestMetric, SystemMetrics,
    UpstreamErrorMetric,
};
use crate::service::ApiResponse;

fn get_label(label_map: &std::collections::HashMap<&str, &str>, key: &str) -> String {
    label_map.get(key).copied().unwrap_or_default().to_string()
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

fn parse_request_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> RequestMetric {
    RequestMetric {
        route: get_label(label_map, "route"),
        method: get_label(label_map, "method"),
        status: get_label(label_map, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_upstream_error_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> UpstreamErrorMetric {
    UpstreamErrorMetric {
        route: get_label(label_map, "route"),
        error_type: get_label(label_map, "error_type"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_plugin_short_circuit_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> PluginShortCircuitMetric {
    PluginShortCircuitMetric {
        route: get_label(label_map, "route"),
        plugin: get_label(label_map, "plugin"),
        status: get_label(label_map, "status"),
        value: m.get_counter().get_value() as u64,
    }
}

fn parse_request_duration_metric(
    m: &prometheus::proto::Metric,
    label_map: &std::collections::HashMap<&str, &str>,
) -> RequestDurationMetric {
    let route = get_label(label_map, "route");
    let method = get_label(label_map, "method");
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

pub async fn metrics_handler() -> impl IntoResponse {
    let metric_families = prometheus::gather();

    let mut active_requests = 0;
    let mut ws_active_connections = 0;
    let mut routes_count = 0;
    let mut config_rebuild_failures = 0;
    let mut route_match_failures = 0;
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
            let mut label_map = std::collections::HashMap::new();
            for lp in m.get_label() {
                label_map.insert(lp.get_name(), lp.get_value());
            }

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
                "process_cpu_seconds_total" => {
                    cpu_seconds_total = m.get_counter().get_value();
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
                    requests_total.push(parse_request_metric(m, &label_map));
                }
                "galax_upstream_errors_total" => {
                    upstream_errors.push(parse_upstream_error_metric(m, &label_map));
                }
                "galax_plugin_short_circuits_total" => {
                    plugin_short_circuits.push(parse_plugin_short_circuit_metric(m, &label_map));
                }
                "galax_request_duration_seconds" => {
                    request_duration.push(parse_request_duration_metric(m, &label_map));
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

    Json(ApiResponse::success(metrics))
}
