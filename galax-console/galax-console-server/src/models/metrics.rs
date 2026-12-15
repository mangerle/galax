use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub open_fds: u64,
    pub max_fds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestMetric {
    pub route: String,
    pub method: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamErrorMetric {
    pub route: String,
    pub error_type: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginShortCircuitMetric {
    pub route: String,
    pub plugin: String,
    pub status: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDurationMetric {
    pub route: String,
    pub method: String,
    pub count: u64,
    pub sum: f64,
    pub avg_duration_ms: f64,
}
