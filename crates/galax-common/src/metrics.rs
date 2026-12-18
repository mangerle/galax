use serde::{Deserialize, Serialize};

use std::cmp::Reverse;

/// 单个高基数明细数组的最大返回条目数；超出时保留热点 Top-(N-1) 并将长尾折叠为 `__other__`，
/// 在封顶序列化体积的同时保持总请求量、总错误数与平均耗时数学守恒。
const MAX_METRIC_SERIES: usize = 200;
const OTHER_BUCKET_LABEL: &str = "__other__";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMetrics {
    pub active_requests: i64,
    pub ws_active_connections: i64,
    pub routes_count: i64,
    pub config_rebuild_failures: u64,
    pub route_match_failures: u64,
    pub auth_fail_closed_total: u64,
    pub requests_total: Vec<RequestMetric>,
    pub upstream_errors: Vec<UpstreamErrorMetric>,
    pub plugin_short_circuits: Vec<PluginShortCircuitMetric>,
    pub request_duration: Vec<RequestDurationMetric>,
    pub cpu_seconds_total: f64,
    pub memory_resident_bytes: u64,
    pub memory_virtual_bytes: u64,
    /// 网关宿主机总物理内存（字节），用于计算进程内存占系统比例；旧版本节点缺省为 0。
    #[serde(default)]
    pub system_memory_total_bytes: u64,
    /// 网关宿主机可用逻辑 CPU 核数，用于将进程 CPU 占用折算为整机占比；旧版本节点缺省为 0。
    #[serde(default)]
    pub cpu_cores: u64,
    pub open_fds: u64,
    pub max_fds: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMetric {
    pub route: String,
    pub method: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamErrorMetric {
    pub route: String,
    pub error_type: String,
    pub value: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginShortCircuitMetric {
    pub route: String,
    pub plugin: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDurationMetric {
    pub route: String,
    pub method: String,
    pub count: u64,
    pub sum: f64,
    pub avg_duration_ms: f64,
}

/// 对聚合后的指标明细执行高基数封顶折叠。
pub fn cap_system_metrics(metrics: &mut SystemMetrics) {
    cap_value_metrics(
        &mut metrics.requests_total,
        MAX_METRIC_SERIES,
        |item| item.value,
        |value| RequestMetric {
            route: OTHER_BUCKET_LABEL.to_string(),
            method: OTHER_BUCKET_LABEL.to_string(),
            status: OTHER_BUCKET_LABEL.to_string(),
            value,
        },
    );
    cap_value_metrics(
        &mut metrics.upstream_errors,
        MAX_METRIC_SERIES,
        |item| item.value,
        |value| UpstreamErrorMetric {
            route: OTHER_BUCKET_LABEL.to_string(),
            error_type: OTHER_BUCKET_LABEL.to_string(),
            value,
        },
    );
    cap_value_metrics(
        &mut metrics.plugin_short_circuits,
        MAX_METRIC_SERIES,
        |item| item.value,
        |value| PluginShortCircuitMetric {
            route: OTHER_BUCKET_LABEL.to_string(),
            plugin: OTHER_BUCKET_LABEL.to_string(),
            status: OTHER_BUCKET_LABEL.to_string(),
            value,
        },
    );
    cap_request_duration_metrics(&mut metrics.request_duration, MAX_METRIC_SERIES);
}

/// 统一按值降序保留 Top-(limit-1)，并将长尾折叠为 `__other__` 桶，使用饱和加法防止计数溢出。
fn cap_value_metrics<T>(
    items: &mut Vec<T>,
    limit: usize,
    value_of: fn(&T) -> u64,
    build_other: fn(u64) -> T,
) {
    if items.len() <= limit || limit == 0 {
        return;
    }
    items.sort_unstable_by_key(|item| Reverse(value_of(item)));
    let tail = items.split_off(limit - 1);
    let tail_total = tail
        .into_iter()
        .fold(0_u64, |acc, item| acc.saturating_add(value_of(&item)));
    if tail_total > 0 {
        items.push(build_other(tail_total));
    }
}

fn cap_request_duration_metrics(items: &mut Vec<RequestDurationMetric>, limit: usize) {
    if items.len() <= limit || limit == 0 {
        return;
    }
    items.sort_unstable_by_key(|item| Reverse(item.count));
    let tail = items.split_off(limit - 1);
    let (tail_count, tail_sum) = tail.into_iter().fold((0_u64, 0.0_f64), |(c, s), item| {
        (c.saturating_add(item.count), s + item.sum)
    });
    if tail_count > 0 {
        items.push(RequestDurationMetric {
            route: OTHER_BUCKET_LABEL.to_string(),
            method: OTHER_BUCKET_LABEL.to_string(),
            count: tail_count,
            sum: tail_sum,
            avg_duration_ms: (tail_sum / tail_count as f64) * 1000.0,
        });
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn cap_metrics_bounds_cardinality_and_preserves_totals() {
        let mut reqs: Vec<RequestMetric> = (1..=250)
            .map(|i| RequestMetric {
                route: format!("r-{i}"),
                method: "GET".to_string(),
                status: "200".to_string(),
                value: i as u64,
            })
            .collect();
        let expected_sum: u64 = reqs.iter().map(|m| m.value).sum();
        cap_value_metrics(
            &mut reqs,
            50,
            |item| item.value,
            |value| RequestMetric {
                route: OTHER_BUCKET_LABEL.to_string(),
                method: OTHER_BUCKET_LABEL.to_string(),
                status: OTHER_BUCKET_LABEL.to_string(),
                value,
            },
        );
        assert_eq!(reqs.len(), 50);
        assert_eq!(reqs[0].value, 250);
        assert_eq!(reqs.last().expect("应存在长尾桶").route, OTHER_BUCKET_LABEL);
        assert_eq!(reqs.iter().map(|m| m.value).sum::<u64>(), expected_sum);

        let mut durations: Vec<RequestDurationMetric> = (1..=100)
            .map(|i| RequestDurationMetric {
                route: format!("r-{i}"),
                method: "GET".to_string(),
                count: i as u64,
                sum: i as f64 * 0.01,
                avg_duration_ms: 10.0,
            })
            .collect();
        let expected_count: u64 = durations.iter().map(|m| m.count).sum();
        cap_request_duration_metrics(&mut durations, 20);
        assert_eq!(durations.len(), 20);
        assert_eq!(
            durations.iter().map(|m| m.count).sum::<u64>(),
            expected_count
        );
    }
}
