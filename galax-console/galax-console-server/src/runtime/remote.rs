//! 独立部署控制台的远程运行时视图（通过节点注册表查询在线网关节点）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::de::DeserializeOwned;

use super::metrics::cap_system_metrics;
use super::{NodeSelector, RuntimeView, paths};
use crate::admin::{AdminStore, NodeRecord};
use crate::models::{
    McpRuntimeStatus, RequestDurationMetric, RequestMetric, ServiceNameItem, ServiceSummary,
    SystemMetrics, UpstreamErrorMetric,
};
use crate::service::SystemInfo;

/// 远程节点查询超时。
const REMOTE_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// 集群聚合时同时向节点发起的最大查询并发数。
const MAX_CONCURRENT_NODE_QUERIES: usize = 16;

#[derive(Clone)]
pub(crate) struct RemoteRuntimeView {
    admin_store: Arc<dyn AdminStore>,
    client: reqwest::Client,
    node_token: String,
}

impl RemoteRuntimeView {
    pub(crate) fn new(
        admin_store: Arc<dyn AdminStore>,
        node_token: String,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(REMOTE_QUERY_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| anyhow::anyhow!("构建节点运行态查询 HTTP 客户端失败: {error}"))?;
        Ok(Self {
            admin_store,
            client,
            node_token,
        })
    }

    async fn list_online_nodes(&self) -> anyhow::Result<Vec<NodeRecord>> {
        let now = now_secs();
        let mut nodes: Vec<NodeRecord> = self
            .admin_store
            .list_nodes(now)
            .await
            .map_err(|error| anyhow::anyhow!("查询节点注册表失败: {error}"))?
            .into_iter()
            .filter(|node| node.online)
            .collect();
        nodes.sort_by(|left, right| {
            right
                .last_heartbeat_at
                .cmp(&left.last_heartbeat_at)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        if nodes.is_empty() {
            anyhow::bail!("当前没有在线的网关节点可查询");
        }
        Ok(nodes)
    }

    async fn resolve_nodes(&self, selector: &NodeSelector) -> anyhow::Result<Vec<NodeRecord>> {
        match selector {
            NodeSelector::Latest => {
                let mut nodes = self.list_online_nodes().await?;
                let latest = nodes.remove(0);
                Ok(vec![latest])
            }
            NodeSelector::Cluster => self.list_online_nodes().await,
            NodeSelector::Node(node_id) => {
                let now = now_secs();
                let nodes = self
                    .admin_store
                    .list_nodes(now)
                    .await
                    .map_err(|error| anyhow::anyhow!("查询节点注册表失败: {error}"))?;
                let Some(node) = nodes.into_iter().find(|node| node.node_id == *node_id) else {
                    anyhow::bail!("节点 [{node_id}] 不存在");
                };
                if !node.online {
                    anyhow::bail!("节点 [{node_id}] 当前离线");
                }
                Ok(vec![node])
            }
        }
    }

    async fn request_node_json<T: DeserializeOwned>(
        &self,
        node: &NodeRecord,
        path: &str,
        query: &[(&str, &str)],
    ) -> anyhow::Result<T> {
        let base = node.api_url.trim_end_matches('/');
        let mut url = reqwest::Url::parse(&format!("{base}{path}")).map_err(|error| {
            anyhow::anyhow!(
                "节点 [{}] 的 api_url 非法({}): {error}",
                node.node_id,
                node.api_url
            )
        })?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        let mut builder = self.client.get(url);
        if !self.node_token.is_empty() {
            builder = builder.header(paths::NODE_TOKEN_HEADER, &self.node_token);
        }
        let response = tokio::time::timeout(REMOTE_QUERY_TIMEOUT, builder.send())
            .await
            .map_err(|_| anyhow::anyhow!("请求节点 [{}] 运行态接口超时", node.node_id))?
            .map_err(|error| {
                anyhow::anyhow!(
                    "请求节点 [{}] 运行态接口失败({}{}): {error}",
                    node.node_id,
                    node.api_url,
                    path
                )
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let preview: String = body.chars().take(256).collect();
            anyhow::bail!(
                "节点 [{}] 运行态接口返回错误(status={status}, path={path}): {preview}",
                node.node_id
            );
        }
        response.json::<T>().await.map_err(|error| {
            anyhow::anyhow!(
                "解析节点 [{}] 运行态响应失败(path={path}): {error}",
                node.node_id
            )
        })
    }

    /// 向多个节点并发拉取同一运行态接口；集群模式下单节点瞬时失败记录告警并使用其余节点结果。
    async fn fetch_many<T: DeserializeOwned + Send + 'static>(
        &self,
        nodes: &[NodeRecord],
        path: &str,
        query: &[(String, String)],
    ) -> anyhow::Result<Vec<T>> {
        let mut set = tokio::task::JoinSet::new();
        let mut remaining = nodes.iter();
        let mut results = Vec::with_capacity(nodes.len());
        let mut errors = Vec::new();
        loop {
            while set.len() < MAX_CONCURRENT_NODE_QUERIES {
                let Some(node) = remaining.next() else {
                    break;
                };
                let view = self.clone();
                let node = node.clone();
                let path = path.to_string();
                let query = query.to_vec();
                set.spawn(async move {
                    let query_refs: Vec<(&str, &str)> = query
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str()))
                        .collect();
                    let result = view.request_node_json::<T>(&node, &path, &query_refs).await;
                    (node.node_id, result)
                });
            }
            let Some(joined) = set.join_next().await else {
                break;
            };
            match joined {
                Ok((_, Ok(value))) => results.push(value),
                Ok((node_id, Err(error))) => {
                    log::warn!("查询节点 [{}] 运行态失败: {}", node_id, error);
                    errors.push(format!("{node_id}: {error}"));
                }
                Err(error) => {
                    log::warn!("节点运行态查询任务异常退出: {}", error);
                    errors.push(format!("join: {error}"));
                }
            }
        }
        if results.is_empty() && !errors.is_empty() {
            anyhow::bail!("查询全部节点运行态失败: {}", errors.join("; "));
        }
        Ok(results)
    }

    async fn fetch_first<T: DeserializeOwned>(
        &self,
        selector: &NodeSelector,
        path: &str,
    ) -> anyhow::Result<T> {
        let nodes = self.resolve_nodes(selector).await?;
        let Some(node) = nodes.first() else {
            anyhow::bail!("当前没有在线的网关节点可查询");
        };
        self.request_node_json(node, path, &[]).await
    }
}

#[async_trait]
impl RuntimeView for RemoteRuntimeView {
    async fn system_info(&self, selector: &NodeSelector) -> anyhow::Result<SystemInfo> {
        self.fetch_first(selector, paths::SYSTEM_INFO).await
    }

    async fn metrics(&self, selector: &NodeSelector) -> anyhow::Result<SystemMetrics> {
        let nodes = self.resolve_nodes(selector).await?;
        if *selector != NodeSelector::Cluster {
            return self.request_node_json(&nodes[0], paths::METRICS, &[]).await;
        }
        let snapshots = self
            .fetch_many::<SystemMetrics>(&nodes, paths::METRICS, &[])
            .await?;
        Ok(aggregate_metrics(snapshots))
    }

    async fn service_names(&self, selector: &NodeSelector) -> anyhow::Result<Vec<ServiceNameItem>> {
        let nodes = self.resolve_nodes(selector).await?;
        if *selector != NodeSelector::Cluster {
            return self
                .request_node_json(&nodes[0], paths::SERVICE_NAMES, &[])
                .await;
        }
        let lists = self
            .fetch_many::<Vec<ServiceNameItem>>(&nodes, paths::SERVICE_NAMES, &[])
            .await?;
        Ok(merge_service_names(lists))
    }

    async fn services(
        &self,
        selector: &NodeSelector,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>> {
        let nodes = self.resolve_nodes(selector).await?;
        let force_refresh = if force_refresh { "true" } else { "false" };
        let mut query: Vec<(String, String)> =
            vec![("force_refresh".to_string(), force_refresh.to_string())];
        if let Some(keyword) = keyword {
            query.push(("keyword".to_string(), keyword.to_string()));
        }
        if *selector != NodeSelector::Cluster {
            let query_refs: Vec<(&str, &str)> = query
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            return self
                .request_node_json(&nodes[0], paths::SERVICES, &query_refs)
                .await;
        }
        let lists = self
            .fetch_many::<Vec<ServiceSummary>>(&nodes, paths::SERVICES, &query)
            .await?;
        Ok(merge_services(lists))
    }

    async fn discovery_active_ids(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<HashSet<String>> {
        let nodes = self.resolve_nodes(selector).await?;
        if *selector != NodeSelector::Cluster {
            let ids: Vec<String> = self
                .request_node_json(&nodes[0], paths::DISCOVERY_ACTIVE, &[])
                .await?;
            return Ok(ids.into_iter().collect());
        }
        let lists = self
            .fetch_many::<Vec<String>>(&nodes, paths::DISCOVERY_ACTIVE, &[])
            .await?;
        Ok(lists.into_iter().flatten().collect())
    }

    async fn mcp_runtime_statuses(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<McpRuntimeStatus>> {
        let nodes = self.resolve_nodes(selector).await?;
        if *selector != NodeSelector::Cluster {
            return self
                .request_node_json(&nodes[0], paths::MCP_RUNTIME, &[])
                .await;
        }
        let lists = self
            .fetch_many::<Vec<McpRuntimeStatus>>(&nodes, paths::MCP_RUNTIME, &[])
            .await?;
        Ok(merge_mcp_statuses(lists))
    }

    async fn mcp_tools(
        &self,
        selector: &NodeSelector,
        service_id: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let nodes = self.resolve_nodes(selector).await?;
        let query = vec![("id".to_string(), service_id.to_string())];
        if *selector != NodeSelector::Cluster {
            return self
                .request_node_json(&nodes[0], paths::MCP_TOOLS, &[("id", service_id)])
                .await;
        }
        let values = self
            .fetch_many::<serde_json::Value>(&nodes, paths::MCP_TOOLS, &query)
            .await?;
        Ok(merge_mcp_tools(values))
    }
}

fn aggregate_metrics(items: Vec<SystemMetrics>) -> SystemMetrics {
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
            *requests
                .entry((metric.route, metric.method, metric.status))
                .or_default() += metric.value;
        }
        for metric in item.upstream_errors {
            *upstream_errors
                .entry((metric.route, metric.error_type))
                .or_default() += metric.value;
        }
        for metric in item.plugin_short_circuits {
            *plugin_short_circuits
                .entry((metric.route, metric.plugin, metric.status))
                .or_default() += metric.value;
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
    requests_total
        .sort_by_key(|item| (item.route.clone(), item.method.clone(), item.status.clone()));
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
    let mut plugin_short_circuits: Vec<crate::models::PluginShortCircuitMetric> =
        plugin_short_circuits
            .into_iter()
            .map(
                |((route, plugin, status), value)| crate::models::PluginShortCircuitMetric {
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

fn merge_service_names(lists: Vec<Vec<ServiceNameItem>>) -> Vec<ServiceNameItem> {
    let capacity = lists.iter().map(Vec::len).sum();
    let mut merged: HashMap<String, ServiceNameItem> = HashMap::with_capacity(capacity);
    for item in lists.into_iter().flatten() {
        merged.entry(item.name.clone()).or_insert(item);
    }
    let mut values: Vec<ServiceNameItem> = merged.into_values().collect();
    values.sort_by(|left, right| left.name.cmp(&right.name));
    values
}

fn merge_services(lists: Vec<Vec<ServiceSummary>>) -> Vec<ServiceSummary> {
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

fn merge_mcp_statuses(lists: Vec<Vec<McpRuntimeStatus>>) -> Vec<McpRuntimeStatus> {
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

fn merge_mcp_tools(values: Vec<serde_json::Value>) -> serde_json::Value {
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

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::memory::MemoryAdminStore;
    use crate::admin::{AdminStore, NodeHeartbeat};
    use crate::models::ServiceInstanceSummary;
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::routing::get;

    #[tokio::test]
    async fn remote_runtime_view_uses_registered_node_and_token() {
        let app = axum::Router::new()
            .route(
                paths::SERVICE_NAMES,
                get(|headers: HeaderMap| async move {
                    if headers
                        .get(paths::NODE_TOKEN_HEADER)
                        .and_then(|value| value.to_str().ok())
                        != Some("node-token")
                    {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"error": "unauthorized"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!([
                            {"name": "demo", "serviceType": "Static"}
                        ])),
                    )
                }),
            )
            .route(
                paths::DISCOVERY_ACTIVE,
                get(|| async { axum::Json(serde_json::json!(["static-1"])) }),
            )
            .route(
                paths::MCP_TOOLS,
                get(|Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query.get("id").map(String::as_str), Some("svc"));
                    axum::Json(serde_json::json!([{"name": "tool-a"}]))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("测试节点端口应绑定成功");
        let addr = listener.local_addr().expect("应能读取监听地址");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let admin_store = Arc::new(MemoryAdminStore::new());
        let now = now_secs();
        admin_store
            .upsert_node_heartbeat(
                NodeHeartbeat {
                    node_id: "node-1".to_string(),
                    name: "node-1".to_string(),
                    api_url: format!("http://{addr}"),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                now,
            )
            .await
            .expect("写入节点心跳应成功");
        let view = RemoteRuntimeView::new(admin_store, "node-token".to_string())
            .expect("构造远程视图应成功");

        let names = view
            .service_names(&NodeSelector::Latest)
            .await
            .expect("查询服务名称应成功");
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].name, "demo");
        let active = view
            .discovery_active_ids(&NodeSelector::Node("node-1".to_string()))
            .await
            .expect("查询发现源应成功");
        assert!(active.contains("static-1"));
        let tools = view
            .mcp_tools(&NodeSelector::Cluster, "svc")
            .await
            .expect("查询 MCP 工具应成功");
        assert_eq!(tools[0]["name"], "tool-a");

        server.abort();
    }

    #[tokio::test]
    async fn remote_runtime_view_reports_when_no_node_online() {
        let view = RemoteRuntimeView::new(Arc::new(MemoryAdminStore::new()), String::new())
            .expect("构造远程视图应成功");
        let error = view
            .service_names(&NodeSelector::Latest)
            .await
            .expect_err("无在线节点应返回错误");
        assert!(error.to_string().contains("没有在线"));
    }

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
