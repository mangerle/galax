//! 集群运行时数据聚合与合并（纯函数，便于独立测试）。

use std::collections::{HashMap, HashSet};

use galax_common::{
    McpRuntimeStatus, PluginShortCircuitMetric, RequestDurationMetric, RequestMetric,
    ServiceNameItem, ServiceSummary, SystemMetrics, UpstreamErrorMetric, cap_system_metrics,
};

pub(super) fn aggregate_metrics(items: Vec<SystemMetrics>) -> SystemMetrics {
    let mut active_requests = 0_i64;
    let mut ws_active_connections = 0_i64;
    let mut routes_count = 0_i64;
    let mut config_rebuild_failures = 0_u64;
    let mut route_match_failures = 0_u64;
    let mut auth_fail_closed_total = 0_u64;
    let mut cpu_seconds_total = 0.0_f64;
    let mut memory_resident_bytes = 0_u64;
    let mut memory_virtual_bytes = 0_u64;
    let mut open_fds = 0_u64;
    let mut max_fds = 0_u64;
    let requests_capacity = items.iter().map(|item| item.requests_total.len()).sum();
    let upstream_capacity = items.iter().map(|item| item.upstream_errors.len()).sum();
    let short_circuit_capacity = items
        .iter()
        .map(|item| item.plugin_short_circuits.len())
        .sum();
    let duration_capacity = items.iter().map(|item| item.request_duration.len()).sum();
    let mut requests: HashMap<(String, String, String), u64> =
        HashMap::with_capacity(requests_capacity);
    let mut upstream_errors: HashMap<(String, String), u64> =
        HashMap::with_capacity(upstream_capacity);
    let mut plugin_short_circuits: HashMap<(String, String, String), u64> =
        HashMap::with_capacity(short_circuit_capacity);
    let mut request_duration: HashMap<(String, String), (u64, f64)> =
        HashMap::with_capacity(duration_capacity);

    for item in items {
        active_requests = active_requests.saturating_add(item.active_requests);
        ws_active_connections = ws_active_connections.saturating_add(item.ws_active_connections);
        routes_count = routes_count.max(item.routes_count);
        config_rebuild_failures =
            config_rebuild_failures.saturating_add(item.config_rebuild_failures);
        route_match_failures = route_match_failures.saturating_add(item.route_match_failures);
        auth_fail_closed_total = auth_fail_closed_total.saturating_add(item.auth_fail_closed_total);
        cpu_seconds_total += item.cpu_seconds_total;
        memory_resident_bytes = memory_resident_bytes.saturating_add(item.memory_resident_bytes);
        memory_virtual_bytes = memory_virtual_bytes.saturating_add(item.memory_virtual_bytes);
        open_fds = open_fds.saturating_add(item.open_fds);
        max_fds = max_fds.saturating_add(item.max_fds);
        for metric in item.requests_total {
            let entry = requests
                .entry((metric.route, metric.method, metric.status))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.upstream_errors {
            let entry = upstream_errors
                .entry((metric.route, metric.error_type))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.plugin_short_circuits {
            let entry = plugin_short_circuits
                .entry((metric.route, metric.plugin, metric.status))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.request_duration {
            let entry = request_duration
                .entry((metric.route, metric.method))
                .or_insert((0, 0.0));
            entry.0 = entry.0.saturating_add(metric.count);
            entry.1 += metric.sum;
        }
    }

    let mut requests_total: Vec<RequestMetric> = requests
        .into_iter()
        .map(|((route, method, status), value)| RequestMetric {
            route,
            method,
            status,
            value,
        })
        .collect();
    requests_total.sort_unstable_by(|left, right| {
        (&left.route, &left.method, &left.status).cmp(&(&right.route, &right.method, &right.status))
    });
    let mut upstream_errors: Vec<UpstreamErrorMetric> = upstream_errors
        .into_iter()
        .map(|((route, error_type), value)| UpstreamErrorMetric {
            route,
            error_type,
            value,
        })
        .collect();
    upstream_errors.sort_unstable_by(|left, right| {
        (&left.route, &left.error_type).cmp(&(&right.route, &right.error_type))
    });
    let mut plugin_short_circuits: Vec<PluginShortCircuitMetric> = plugin_short_circuits
        .into_iter()
        .map(
            |((route, plugin, status), value)| PluginShortCircuitMetric {
                route,
                plugin,
                status,
                value,
            },
        )
        .collect();
    plugin_short_circuits.sort_unstable_by(|left, right| {
        (&left.route, &left.plugin, &left.status).cmp(&(&right.route, &right.plugin, &right.status))
    });
    let mut request_duration: Vec<RequestDurationMetric> = request_duration
        .into_iter()
        .map(|((route, method), (count, sum))| RequestDurationMetric {
            route,
            method,
            count,
            sum,
            avg_duration_ms: if count > 0 {
                (sum / count as f64) * 1000.0
            } else {
                0.0
            },
        })
        .collect();
    request_duration.sort_unstable_by(|left, right| {
        (&left.route, &left.method).cmp(&(&right.route, &right.method))
    });

    let mut merged = SystemMetrics {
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
    cap_system_metrics(&mut merged);
    merged
}

pub(super) fn merge_service_names(lists: Vec<Vec<ServiceNameItem>>) -> Vec<ServiceNameItem> {
    let capacity = lists.iter().map(Vec::len).sum();
    let mut merged: HashMap<String, ServiceNameItem> = HashMap::with_capacity(capacity);
    for item in lists.into_iter().flatten() {
        merged.entry(item.name.clone()).or_insert(item);
    }
    let mut values: Vec<ServiceNameItem> = merged.into_values().collect();
    values.sort_by(|left, right| left.name.cmp(&right.name));
    values
}

pub(super) fn merge_services(lists: Vec<Vec<ServiceSummary>>) -> Vec<ServiceSummary> {
    let capacity = lists.iter().map(Vec::len).sum();
    let mut merged: HashMap<String, ServiceSummary> = HashMap::with_capacity(capacity);
    for service in lists.into_iter().flatten() {
        let Some(existing) = merged.get_mut(&service.name) else {
            merged.insert(service.name.clone(), service);
            continue;
        };
        for endpoint in service.endpoints {
            if !existing.endpoints.contains(&endpoint) {
                existing.endpoints.push(endpoint);
            }
        }
        for instance in service.instances {
            if let Some(existing_instance) = existing
                .instances
                .iter_mut()
                .find(|item| item.ip == instance.ip && item.port == instance.port)
            {
                existing_instance.healthy = existing_instance.healthy && instance.healthy;
            } else {
                existing.instances.push(instance);
            }
        }
        if existing.namespace == "default" && service.namespace != "default" {
            existing.namespace = service.namespace;
        }
    }
    let mut values: Vec<ServiceSummary> = merged.into_values().collect();
    values.sort_by(|left, right| left.name.cmp(&right.name));
    values
}

pub(super) fn merge_mcp_statuses(lists: Vec<Vec<McpRuntimeStatus>>) -> Vec<McpRuntimeStatus> {
    let capacity = lists.iter().map(Vec::len).sum();
    let mut merged: HashMap<String, McpRuntimeStatus> = HashMap::with_capacity(capacity);
    for item in lists.into_iter().flatten() {
        merged
            .entry(item.service_id.clone())
            .and_modify(|existing| {
                existing.tool_count = existing.tool_count.max(item.tool_count);
                existing.enabled = existing.enabled || item.enabled;
            })
            .or_insert(item);
    }
    let mut values: Vec<McpRuntimeStatus> = merged.into_values().collect();
    values.sort_by(|left, right| left.service_id.cmp(&right.service_id));
    values
}

pub(super) fn merge_mcp_tools(values: Vec<serde_json::Value>) -> serde_json::Value {
    let capacity = values
        .iter()
        .filter_map(serde_json::Value::as_array)
        .map(Vec::len)
        .sum();
    let mut merged = Vec::with_capacity(capacity);
    let mut seen_names = HashSet::new();
    for value in values {
        let Some(array) = value.as_array() else {
            continue;
        };
        for tool in array {
            let name = tool.get("name").and_then(serde_json::Value::as_str);
            if let Some(name) = name
                && !seen_names.insert(name.to_string())
            {
                continue;
            }
            merged.push(tool.clone());
        }
    }
    serde_json::Value::Array(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::{
        RequestDurationMetric, RequestMetric, ServiceInstanceSummary, UpstreamErrorMetric,
    };

    #[test]
    fn aggregate_metrics_sums_counters_and_caps_series() {
        let make = |base: u64| SystemMetrics {
            active_requests: 2,
            ws_active_connections: 3,
            routes_count: 5,
            config_rebuild_failures: 1,
            route_match_failures: 2,
            auth_fail_closed_total: 1,
            requests_total: vec![RequestMetric {
                route: "r".to_string(),
                method: "GET".to_string(),
                status: "200".to_string(),
                value: base,
            }],
            upstream_errors: vec![UpstreamErrorMetric {
                route: "r".to_string(),
                error_type: "Timeout".to_string(),
                value: base,
            }],
            plugin_short_circuits: vec![],
            request_duration: vec![RequestDurationMetric {
                route: "r".to_string(),
                method: "GET".to_string(),
                count: 10,
                sum: 1.0,
                avg_duration_ms: 100.0,
            }],
            cpu_seconds_total: 1.5,
            memory_resident_bytes: 100,
            memory_virtual_bytes: 200,
            open_fds: 10,
            max_fds: 100,
        };
        let merged = aggregate_metrics(vec![make(10), make(20)]);
        assert_eq!(merged.active_requests, 4);
        assert_eq!(merged.routes_count, 5);
        assert_eq!(merged.requests_total[0].value, 30);
        assert_eq!(merged.upstream_errors[0].value, 30);
        assert_eq!(merged.request_duration[0].count, 20);
        assert_eq!(merged.memory_resident_bytes, 200);
        assert_eq!(merged.cpu_seconds_total, 3.0);
    }

    #[test]
    fn merge_services_deduplicates_instances_and_merges_tools() {
        let service = |ip: &str, healthy: bool| ServiceSummary {
            name: "svc".to_string(),
            port: 80,
            namespace: "default".to_string(),
            service_type: "Static".to_string(),
            endpoints: vec![format!("{ip}:80")],
            instances: vec![ServiceInstanceSummary {
                ip: ip.to_string(),
                port: 80,
                weight: 1,
                healthy,
                protocol: "HTTP".to_string(),
                metadata: Default::default(),
            }],
            config: Default::default(),
        };
        let merged = merge_services(vec![
            vec![service("10.0.0.1", true)],
            vec![service("10.0.0.1", false), service("10.0.0.2", true)],
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].instances.len(), 2);
        assert!(!merged[0].instances[0].healthy);
        assert_eq!(
            merge_mcp_tools(vec![
                serde_json::json!([{"name":"a"},{"name":"b"}]),
                serde_json::json!([{"name":"b"},{"name":"c"}])
            ]),
            serde_json::json!([{"name":"a"},{"name":"b"},{"name":"c"}])
        );
    }
}
