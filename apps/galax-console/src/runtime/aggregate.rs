//! 集群运行时数据聚合与合并（纯函数，便于独立测试）。

use std::collections::{HashMap, HashSet};

use galax_common::{
    McpRuntimeStatus, PluginShortCircuitMetric, RequestDurationMetric, RequestMetric,
    ServiceNameItem, ServiceSummary, SystemMetrics, UpstreamErrorMetric, cap_system_metrics,
};

/// 指标明细多维归并累加器，解耦标量指标汇总与高基数序列分组排序。
struct MetricsSeriesAccumulator {
    requests: HashMap<(String, String, String), u64>,
    upstream_errors: HashMap<(String, String), u64>,
    plugin_short_circuits: HashMap<(String, String, String), u64>,
    request_duration: HashMap<(String, String), (u64, f64)>,
}

impl MetricsSeriesAccumulator {
    fn with_capacity_for(items: &[SystemMetrics]) -> Self {
        Self {
            requests: HashMap::with_capacity(items.iter().map(|i| i.requests_total.len()).sum()),
            upstream_errors: HashMap::with_capacity(
                items.iter().map(|i| i.upstream_errors.len()).sum(),
            ),
            plugin_short_circuits: HashMap::with_capacity(
                items.iter().map(|i| i.plugin_short_circuits.len()).sum(),
            ),
            request_duration: HashMap::with_capacity(
                items.iter().map(|i| i.request_duration.len()).sum(),
            ),
        }
    }

    fn push_series(&mut self, item: SystemMetrics) {
        for metric in item.requests_total {
            let entry = self
                .requests
                .entry((metric.route, metric.method, metric.status))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.upstream_errors {
            let entry = self
                .upstream_errors
                .entry((metric.route, metric.error_type))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.plugin_short_circuits {
            let entry = self
                .plugin_short_circuits
                .entry((metric.route, metric.plugin, metric.status))
                .or_default();
            *entry = entry.saturating_add(metric.value);
        }
        for metric in item.request_duration {
            let entry = self
                .request_duration
                .entry((metric.route, metric.method))
                .or_insert((0, 0.0));
            entry.0 = entry.0.saturating_add(metric.count);
            entry.1 += metric.sum;
        }
    }

    fn into_sorted_series(
        self,
    ) -> (
        Vec<RequestMetric>,
        Vec<UpstreamErrorMetric>,
        Vec<PluginShortCircuitMetric>,
        Vec<RequestDurationMetric>,
    ) {
        let mut requests_total: Vec<RequestMetric> = self
            .requests
            .into_iter()
            .map(|((route, method, status), value)| RequestMetric {
                route,
                method,
                status,
                value,
            })
            .collect();
        requests_total.sort_unstable_by(|left, right| {
            (&left.route, &left.method, &left.status).cmp(&(
                &right.route,
                &right.method,
                &right.status,
            ))
        });

        let mut upstream_errors: Vec<UpstreamErrorMetric> = self
            .upstream_errors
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

        let mut plugin_short_circuits: Vec<PluginShortCircuitMetric> = self
            .plugin_short_circuits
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
            (&left.route, &left.plugin, &left.status).cmp(&(
                &right.route,
                &right.plugin,
                &right.status,
            ))
        });

        let mut request_duration: Vec<RequestDurationMetric> = self
            .request_duration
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

        (
            requests_total,
            upstream_errors,
            plugin_short_circuits,
            request_duration,
        )
    }
}

pub(super) fn aggregate_metrics(items: Vec<SystemMetrics>) -> SystemMetrics {
    let mut series = MetricsSeriesAccumulator::with_capacity_for(&items);
    let mut merged = SystemMetrics::default();

    for mut item in items {
        merged.active_requests = merged.active_requests.saturating_add(item.active_requests);
        merged.ws_active_connections = merged
            .ws_active_connections
            .saturating_add(item.ws_active_connections);
        merged.routes_count = merged.routes_count.max(item.routes_count);
        merged.config_rebuild_failures = merged
            .config_rebuild_failures
            .saturating_add(item.config_rebuild_failures);
        merged.route_match_failures = merged
            .route_match_failures
            .saturating_add(item.route_match_failures);
        merged.auth_fail_closed_total = merged
            .auth_fail_closed_total
            .saturating_add(item.auth_fail_closed_total);
        merged.cpu_seconds_total += item.cpu_seconds_total;
        merged.memory_resident_bytes = merged
            .memory_resident_bytes
            .saturating_add(item.memory_resident_bytes);
        merged.memory_virtual_bytes = merged
            .memory_virtual_bytes
            .saturating_add(item.memory_virtual_bytes);
        merged.system_memory_total_bytes = merged
            .system_memory_total_bytes
            .saturating_add(item.system_memory_total_bytes);
        merged.cpu_cores = merged.cpu_cores.saturating_add(item.cpu_cores);
        merged.open_fds = merged.open_fds.saturating_add(item.open_fds);
        merged.max_fds = merged.max_fds.saturating_add(item.max_fds);

        let item_series = SystemMetrics {
            requests_total: std::mem::take(&mut item.requests_total),
            upstream_errors: std::mem::take(&mut item.upstream_errors),
            plugin_short_circuits: std::mem::take(&mut item.plugin_short_circuits),
            request_duration: std::mem::take(&mut item.request_duration),
            ..Default::default()
        };
        series.push_series(item_series);
    }

    let (requests_total, upstream_errors, plugin_short_circuits, request_duration) =
        series.into_sorted_series();
    merged.requests_total = requests_total;
    merged.upstream_errors = upstream_errors;
    merged.plugin_short_circuits = plugin_short_circuits;
    merged.request_duration = request_duration;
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
            system_memory_total_bytes: 1000,
            cpu_cores: 4,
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
        assert_eq!(merged.system_memory_total_bytes, 2000);
        assert_eq!(merged.cpu_cores, 8);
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
