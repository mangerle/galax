//! 独立部署控制台的远程运行时视图（通过节点注册表查询在线网关节点）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use tokio::task::{Id, JoinError, JoinSet};

use super::RuntimeNodeError;
use super::aggregate::{
    aggregate_metrics, merge_mcp_statuses, merge_mcp_tools, merge_service_names, merge_services,
};
use crate::admin::{NodeRecord, NodeRegistryStore};
use crate::application::security::now_secs_i64;
use galax_common::{
    ConfigApplyStatus, McpRuntimeStatus, NodeConfigApplyStatus, NodeSelector, ServiceNameItem,
    ServiceSummary, SystemInfo, SystemMetrics, paths,
};
use galax_model::SecretString;

/// 远程节点查询超时。
const REMOTE_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// 集群聚合时同时向节点发起的最大查询并发数。
const MAX_CONCURRENT_NODE_QUERIES: usize = 16;
/// 节点列表短时缓存 TTL：减少高并发请求反复查询管理端节点注册表。
const NODE_LIST_CACHE_TTL: Duration = Duration::from_secs(1);
/// 运行指标快照短时缓存 TTL：吸收多用户轮询造成的集群指标扇出风暴。
const METRICS_SNAPSHOT_CACHE_TTL: Duration = Duration::from_secs(2);
/// 节点配置生效状态快照缓存 TTL：与前端轮询解耦，吸收多用户/多页签的集群状态扇出。
const CONFIG_STATUS_CACHE_TTL: Duration = Duration::from_secs(2);
/// 配置状态缓存最大条目数。
const MAX_CONFIG_STATUS_CACHE_ENTRIES: usize = 256;
/// 运行指标缓存最大条目数，防止节点大量更替或异常查询导致内存无界增长。
const MAX_METRICS_CACHE_ENTRIES: usize = 256;
/// 单次节点运行态 HTTP 响应体读取上限（8MB），防止异常节点返回超大响应撑爆控制台内存。
const MAX_REMOTE_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// 错误响应预览读取上限（4KB）。
const MAX_REMOTE_ERROR_PREVIEW_BYTES: usize = 4 * 1024;

#[derive(Default)]
struct RemoteCache {
    nodes: Option<(Instant, Arc<Vec<NodeRecord>>)>,
    metrics: HashMap<NodeSelector, (Instant, Arc<SystemMetrics>)>,
    config_status: HashMap<NodeSelector, (Instant, Arc<Vec<NodeConfigApplyStatus>>)>,
}

#[derive(Clone)]
pub(crate) struct NodeRuntimeClient {
    admin_store: Arc<dyn NodeRegistryStore>,
    client: reqwest::Client,
    node_token: SecretString,
    cache: Arc<Mutex<RemoteCache>>,
    /// 节点列表刷新 Singleflight 锁，防止 TTL 过期瞬间多请求同时穿透查询数据库。
    nodes_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    /// 按 `NodeSelector` 分组的指标刷新 Singleflight 锁，防止多面板轮询在过期瞬间触发扇出风暴。
    metrics_inflight: Arc<Mutex<HashMap<NodeSelector, Arc<tokio::sync::Mutex<()>>>>>,
    /// 按 `NodeSelector` 分组的配置状态刷新 Singleflight 锁。
    config_status_inflight: Arc<Mutex<HashMap<NodeSelector, Arc<tokio::sync::Mutex<()>>>>>,
}

/// 将 JoinSet 单条完成结果写回结果列表；任务 panic/取消等 JoinError 按任务 ID 映射回目标节点。
fn record_join_outcome<T>(
    joined: Result<(Id, (String, anyhow::Result<T>)), JoinError>,
    task_nodes: &mut HashMap<Id, String>,
    results: &mut Vec<(String, anyhow::Result<T>)>,
) {
    match joined {
        Ok((task_id, (node_id, result))) => {
            task_nodes.remove(&task_id);
            results.push((node_id, result));
        }
        Err(error) => {
            let node_id = task_nodes
                .remove(&error.id())
                .unwrap_or_else(|| "<unknown>".to_string());
            results.push((
                node_id,
                Err(anyhow::anyhow!("节点运行态查询任务异常退出: {error}")),
            ));
        }
    }
}

impl NodeRuntimeClient {
    pub(crate) fn new(
        admin_store: Arc<dyn NodeRegistryStore>,
        node_token: SecretString,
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
            cache: Arc::new(Mutex::new(RemoteCache::default())),
            nodes_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            metrics_inflight: Arc::new(Mutex::new(HashMap::new())),
            config_status_inflight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn cached_nodes_if_fresh(&self) -> Option<Arc<Vec<NodeRecord>>> {
        let guard = self.cache.lock();
        guard.nodes.as_ref().and_then(|(captured_at, nodes)| {
            (captured_at.elapsed() < NODE_LIST_CACHE_TTL).then(|| Arc::clone(nodes))
        })
    }

    pub(crate) async fn list_nodes_cached(&self) -> anyhow::Result<Arc<Vec<NodeRecord>>> {
        if let Some(nodes) = self.cached_nodes_if_fresh() {
            return Ok(nodes);
        }
        let _refresh_guard = self.nodes_refresh_lock.lock().await;
        if let Some(nodes) = self.cached_nodes_if_fresh() {
            return Ok(nodes);
        }
        let nodes = Arc::new(
            self.admin_store
                .list_nodes(now_secs_i64())
                .await
                .map_err(|error| anyhow::anyhow!("查询节点注册表失败: {error}"))?,
        );
        self.cache.lock().nodes = Some((Instant::now(), Arc::clone(&nodes)));
        Ok(nodes)
    }

    pub(crate) async fn list_online_nodes(&self) -> anyhow::Result<Vec<NodeRecord>> {
        let mut nodes: Vec<NodeRecord> = self
            .list_nodes_cached()
            .await?
            .iter()
            .filter(|node| node.online)
            .cloned()
            .collect();
        nodes.sort_by(|left, right| {
            right
                .last_heartbeat_at
                .cmp(&left.last_heartbeat_at)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        if nodes.is_empty() {
            return Err(anyhow::Error::new(RuntimeNodeError::NoOnlineNode));
        }
        Ok(nodes)
    }

    pub(crate) async fn resolve_nodes(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<NodeRecord>> {
        match selector {
            NodeSelector::Latest => {
                let mut nodes = self.list_online_nodes().await?;
                let latest = nodes.remove(0);
                Ok(vec![latest])
            }
            NodeSelector::Cluster => self.list_online_nodes().await,
            NodeSelector::Node(node_id) => {
                let nodes = self.list_nodes_cached().await?;
                let Some(node) = nodes.iter().find(|node| node.node_id == *node_id).cloned() else {
                    return Err(anyhow::Error::new(RuntimeNodeError::NodeNotFound(
                        node_id.clone(),
                    )));
                };
                if !node.online {
                    return Err(anyhow::Error::new(RuntimeNodeError::NodeOffline(
                        node_id.clone(),
                    )));
                }
                Ok(vec![node])
            }
        }
    }

    fn cached_metrics(&self, selector: &NodeSelector) -> Option<Arc<SystemMetrics>> {
        let guard = self.cache.lock();
        guard
            .metrics
            .get(selector)
            .and_then(|(captured_at, metrics)| {
                (captured_at.elapsed() < METRICS_SNAPSHOT_CACHE_TTL).then(|| Arc::clone(metrics))
            })
    }

    fn store_metrics(&self, selector: NodeSelector, metrics: Arc<SystemMetrics>) {
        let mut guard = self.cache.lock();
        guard
            .metrics
            .retain(|_, (captured_at, _)| captured_at.elapsed() < METRICS_SNAPSHOT_CACHE_TTL);
        if guard.metrics.len() < MAX_METRICS_CACHE_ENTRIES {
            guard.metrics.insert(selector, (Instant::now(), metrics));
        }
    }

    pub(crate) async fn fetch_metrics(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<SystemMetrics> {
        let nodes = self.resolve_nodes(selector).await?;
        if *selector != NodeSelector::Cluster {
            return self.request_node_json(&nodes[0], paths::METRICS, &[]).await;
        }
        let snapshots = self
            .fetch_many::<SystemMetrics>(&nodes, paths::METRICS, &[])
            .await?;
        Ok(aggregate_metrics(snapshots))
    }

    pub(crate) async fn request_node_json<T: DeserializeOwned>(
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
            builder = builder.header(paths::NODE_TOKEN_HEADER, self.node_token.expose_secret());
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
            let preview_bytes =
                read_bounded_response_bytes(response, MAX_REMOTE_ERROR_PREVIEW_BYTES, false)
                    .await
                    .unwrap_or_default();
            let body = String::from_utf8_lossy(&preview_bytes);
            let preview: String = body.chars().take(256).collect();
            anyhow::bail!(
                "节点 [{}] 运行态接口返回错误(status={status}, path={path}): {preview}",
                node.node_id
            );
        }
        let bytes = read_bounded_response_bytes(response, MAX_REMOTE_RESPONSE_BYTES, true)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "读取节点 [{}] 运行态响应体失败(path={path}): {error}",
                    node.node_id
                )
            })?;
        serde_json::from_slice::<T>(&bytes).map_err(|error| {
            anyhow::anyhow!(
                "解析节点 [{}] 运行态响应失败(path={path}): {error}",
                node.node_id
            )
        })
    }

    /// 以有界并发向节点集合查询同一运行态接口，并保证每个目标节点都产出一条结果。
    ///
    /// 任务 panic/取消等 `JoinError` 通过任务 ID 映射回对应节点，避免静默丢失节点状态。
    async fn fetch_many_outcomes<T: DeserializeOwned + Send + 'static>(
        &self,
        nodes: &[NodeRecord],
        path: &str,
        query: &[(String, String)],
    ) -> Vec<(String, anyhow::Result<T>)> {
        let mut results = Vec::with_capacity(nodes.len());
        let mut tasks = JoinSet::new();
        let mut task_nodes: HashMap<Id, String> =
            HashMap::with_capacity(MAX_CONCURRENT_NODE_QUERIES);
        let mut remaining = nodes.iter();
        loop {
            while tasks.len() < MAX_CONCURRENT_NODE_QUERIES {
                let Some(node) = remaining.next() else {
                    break;
                };
                let view = self.clone();
                let node = node.clone();
                let path = path.to_string();
                let query = query.to_vec();
                let task_node_id = node.node_id.clone();
                let mapped_node_id = node.node_id.clone();
                let handle = tasks.spawn(async move {
                    let query_refs: Vec<(&str, &str)> = query
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str()))
                        .collect();
                    let result = view.request_node_json::<T>(&node, &path, &query_refs).await;
                    (task_node_id, result)
                });
                task_nodes.insert(handle.id(), mapped_node_id);
            }
            let Some(joined) = tasks.join_next_with_id().await else {
                break;
            };
            record_join_outcome(joined, &mut task_nodes, &mut results);
        }
        results
    }

    /// 向多个节点并发拉取同一运行态接口；集群模式下单节点瞬时失败记录告警并使用其余节点结果。
    pub(crate) async fn fetch_many<T: DeserializeOwned + Send + 'static>(
        &self,
        nodes: &[NodeRecord],
        path: &str,
        query: &[(String, String)],
    ) -> anyhow::Result<Vec<T>> {
        let outcomes = self.fetch_many_outcomes::<T>(nodes, path, query).await;
        let mut results = Vec::with_capacity(outcomes.len());
        let mut errors = Vec::new();
        for (node_id, outcome) in outcomes {
            match outcome {
                Ok(value) => results.push(value),
                Err(error) => {
                    log::warn!("查询节点 [{}] 运行态失败: {}", node_id, error);
                    errors.push(format!("{node_id}: {error}"));
                }
            }
        }
        if results.is_empty() && !errors.is_empty() {
            anyhow::bail!("查询全部节点运行态失败: {}", errors.join("; "));
        }
        Ok(results)
    }

    pub(crate) async fn fetch_first<T: DeserializeOwned>(
        &self,
        selector: &NodeSelector,
        path: &str,
    ) -> anyhow::Result<T> {
        let nodes = self.resolve_nodes(selector).await?;
        let Some(node) = nodes.first() else {
            return Err(anyhow::Error::new(RuntimeNodeError::NoOnlineNode));
        };
        self.request_node_json(node, path, &[]).await
    }
}

impl NodeRuntimeClient {
    pub(crate) async fn system_info(&self, selector: &NodeSelector) -> anyhow::Result<SystemInfo> {
        self.fetch_first(selector, paths::SYSTEM_INFO).await
    }

    /// 查询目标节点的动态配置发布与生效状态；单节点查询失败以节点级错误返回，
    /// 便于界面同时展示成功节点的状态与失败节点的原因。
    fn cached_config_status(
        &self,
        selector: &NodeSelector,
    ) -> Option<Arc<Vec<NodeConfigApplyStatus>>> {
        let guard = self.cache.lock();
        guard
            .config_status
            .get(selector)
            .and_then(|(captured_at, statuses)| {
                (captured_at.elapsed() < CONFIG_STATUS_CACHE_TTL).then(|| Arc::clone(statuses))
            })
    }

    fn store_config_status(
        &self,
        selector: NodeSelector,
        statuses: Arc<Vec<NodeConfigApplyStatus>>,
    ) {
        let mut guard = self.cache.lock();
        guard
            .config_status
            .retain(|_, (captured_at, _)| captured_at.elapsed() < CONFIG_STATUS_CACHE_TTL);
        if guard.config_status.len() < MAX_CONFIG_STATUS_CACHE_ENTRIES {
            guard
                .config_status
                .insert(selector, (Instant::now(), statuses));
        }
    }

    fn config_status_singleflight_lock(
        &self,
        selector: &NodeSelector,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut inflight = self.config_status_inflight.lock();
        if inflight.len() >= MAX_CONFIG_STATUS_CACHE_ENTRIES && !inflight.contains_key(selector) {
            inflight.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        inflight
            .entry(selector.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) async fn config_apply_status(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<NodeConfigApplyStatus>> {
        if let Some(cached) = self.cached_config_status(selector) {
            return Ok(cached.as_ref().clone());
        }
        let lock = self.config_status_singleflight_lock(selector);
        let _guard = lock.lock().await;
        if let Some(cached) = self.cached_config_status(selector) {
            return Ok(cached.as_ref().clone());
        }
        let nodes = self.resolve_nodes(selector).await?;
        let outcomes = self
            .fetch_many_outcomes::<ConfigApplyStatus>(&nodes, paths::CONFIG_APPLY_STATUS, &[])
            .await;
        let mut results = Vec::with_capacity(outcomes.len());
        for (node_id, outcome) in outcomes {
            match outcome {
                Ok(status) => results.push(NodeConfigApplyStatus {
                    node_id,
                    status: Some(status),
                    error: None,
                }),
                Err(error) => {
                    log::debug!("查询节点 [{}] 配置生效状态失败: {}", node_id, error);
                    results.push(NodeConfigApplyStatus {
                        node_id,
                        status: None,
                        error: Some(error.to_string()),
                    });
                }
            }
        }
        results.sort_by(|left, right| left.node_id.cmp(&right.node_id));
        self.store_config_status(selector.clone(), Arc::new(results.clone()));
        Ok(results)
    }

    fn metrics_singleflight_lock(&self, selector: &NodeSelector) -> Arc<tokio::sync::Mutex<()>> {
        let mut inflight = self.metrics_inflight.lock();
        if inflight.len() >= MAX_METRICS_CACHE_ENTRIES && !inflight.contains_key(selector) {
            inflight.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        inflight
            .entry(selector.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) async fn metrics(&self, selector: &NodeSelector) -> anyhow::Result<SystemMetrics> {
        if let Some(cached) = self.cached_metrics(selector) {
            return Ok((*cached).clone());
        }
        let lock = self.metrics_singleflight_lock(selector);
        let _guard = lock.lock().await;
        if let Some(cached) = self.cached_metrics(selector) {
            return Ok((*cached).clone());
        }
        let metrics = self.fetch_metrics(selector).await?;
        self.store_metrics(selector.clone(), Arc::new(metrics.clone()));
        Ok(metrics)
    }

    pub(crate) async fn service_names(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<ServiceNameItem>> {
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

    pub(crate) async fn services(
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

    pub(crate) async fn discovery_active_ids(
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

    pub(crate) async fn mcp_runtime_statuses(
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

    pub(crate) async fn mcp_tools(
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

/// 有界流式读取远程节点 HTTP 响应体；`strict_limit` 为 `true` 时超限报错，为 `false` 时截断预览。
async fn read_bounded_response_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
    strict_limit: bool,
) -> anyhow::Result<Vec<u8>> {
    if strict_limit
        && let Some(content_length) = response.content_length()
        && content_length > max_bytes as u64
    {
        anyhow::bail!("节点响应体声明大小 ({content_length} 字节) 超出 {max_bytes} 字节上限");
    }
    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            if strict_limit {
                anyhow::bail!("节点响应体实际读取大小超出 {max_bytes} 字节上限");
            }
            let remaining = max_bytes.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..remaining]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::NodeRegistration;
    use crate::admin::memory::MemoryAdminStore;
    use async_trait::async_trait;
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use std::collections::HashMap;

    #[tokio::test]
    pub(crate) async fn remote_runtime_client_uses_registered_node_and_token() {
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
            )
            .route(
                paths::CONFIG_APPLY_STATUS,
                get(|| async {
                    axum::Json(serde_json::json!({
                        "state": "failed",
                        "lifecycle": "ready",
                        "activeGeneration": 2,
                        "activeRevision": 1,
                        "desiredRevision": 3,
                        "activeRoutesCount": 1,
                        "activeStaticSites": [],
                        "lastAttemptRevision": 3,
                        "lastSuccessRevision": 1,
                        "lastSuccessGeneration": 2,
                        "lastSuccessAtMs": 1_700_000_000_000_i64,
                        "failureCount": 1,
                        "pendingDimensions": ["StaticSites"],
                        "lastFailure": {
                            "category": "static_site_root_not_found",
                            "message": "root 不存在",
                            "attemptedRevision": 3,
                            "occurredAtMs": 1_700_000_001_000_i64,
                            "entities": [{
                                "entityType": "static_site",
                                "entityId": "web",
                                "reason": "root 不存在",
                                "detail": "/data/missing"
                            }]
                        }
                    }))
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
        let now = now_secs_i64();
        admin_store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: "node-1".to_string(),
                    api_url: format!("http://{addr}"),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                now,
            )
            .await
            .expect("写入节点心跳应成功");
        let view = NodeRuntimeClient::new(admin_store, "node-token".to_string().into())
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
        let statuses = view
            .config_apply_status(&NodeSelector::Latest)
            .await
            .expect("查询节点配置生效状态应成功");
        assert_eq!(statuses.len(), 1);
        let status = statuses[0].status.as_ref().expect("节点配置状态应解析成功");
        assert_eq!(status.state, galax_common::ConfigApplyState::Failed);
        assert_eq!(status.active_generation, 2);
        assert_eq!(
            status
                .last_failure
                .as_ref()
                .map(|failure| failure.category.as_str()),
            Some("static_site_root_not_found")
        );

        server.abort();
    }

    #[tokio::test]
    pub(crate) async fn remote_runtime_client_reports_when_no_node_online() {
        let view = NodeRuntimeClient::new(Arc::new(MemoryAdminStore::new()), String::new().into())
            .expect("构造远程视图应成功");
        let error = view
            .service_names(&NodeSelector::Latest)
            .await
            .expect_err("无在线节点应返回错误");
        assert!(error.to_string().contains("没有在线"));
    }
    #[tokio::test]
    pub(crate) async fn remote_runtime_client_caches_metrics_per_selector() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let route_hits = hits.clone();
        let app = axum::Router::new().route(
            paths::METRICS,
            get(move || {
                let hits = route_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(SystemMetrics::default())
                }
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
        admin_store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: "node-1".to_string(),
                    api_url: format!("http://{addr}"),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                now_secs_i64(),
            )
            .await
            .expect("写入节点心跳应成功");
        let view =
            NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

        view.metrics(&NodeSelector::Cluster)
            .await
            .expect("首次集群指标查询应成功");
        view.metrics(&NodeSelector::Cluster)
            .await
            .expect("缓存命中集群指标查询应成功");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "集群指标扇出应命中短时缓存");

        view.metrics(&NodeSelector::Latest)
            .await
            .expect("首次最近节点指标查询应成功");
        view.metrics(&NodeSelector::Latest)
            .await
            .expect("缓存命中最近节点指标查询应成功");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "不同节点选择维度应独立缓存");

        server.abort();
    }

    struct CountingNodeStore {
        inner: MemoryAdminStore,
        list_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl NodeRegistryStore for CountingNodeStore {
        async fn upsert_node_heartbeat(
            &self,
            registration: NodeRegistration,
            now: i64,
        ) -> crate::admin::AdminResult<()> {
            self.inner.upsert_node_heartbeat(registration, now).await
        }

        async fn list_nodes(&self, now: i64) -> crate::admin::AdminResult<Vec<NodeRecord>> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.list_nodes(now).await
        }

        async fn prune_expired_nodes(&self, cutoff: i64) -> crate::admin::AdminResult<u64> {
            self.inner.prune_expired_nodes(cutoff).await
        }
    }

    #[tokio::test]
    pub(crate) async fn remote_runtime_client_caches_node_list() {
        use std::sync::atomic::Ordering;

        let store = Arc::new(CountingNodeStore {
            inner: MemoryAdminStore::new(),
            list_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: "node-1".to_string(),
                    api_url: "http://127.0.0.1:9000".to_string(),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                now_secs_i64(),
            )
            .await
            .expect("写入节点心跳应成功");
        let view = NodeRuntimeClient::new(store.clone(), String::new().into())
            .expect("构造远程视图应成功");
        view.list_online_nodes()
            .await
            .expect("首次在线节点查询应成功");
        view.list_online_nodes()
            .await
            .expect("缓存命中在线节点查询应成功");
        assert_eq!(
            store.list_calls.load(Ordering::SeqCst),
            1,
            "短时内节点列表查询应复用缓存"
        );
    }

    fn minimal_status_json() -> serde_json::Value {
        serde_json::json!({
            "state": "applied",
            "lifecycle": "ready",
            "activeGeneration": 1,
            "activeRevision": 0,
            "activeRoutesCount": 0,
            "failureCount": 0
        })
    }

    async fn register_node(store: &MemoryAdminStore, node_id: &str, port: u16) {
        store
            .upsert_node_heartbeat(
                NodeRegistration {
                    node_id: node_id.to_string(),
                    api_url: format!("http://127.0.0.1:{port}"),
                    version: "1.0.0".to_string(),
                    started_at: 1,
                    metadata: String::new(),
                },
                now_secs_i64(),
            )
            .await
            .expect("写入节点心跳应成功");
    }

    #[tokio::test]
    pub(crate) async fn config_apply_status_preserves_per_node_errors() {
        let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("测试节点端口应绑定成功");
        let ok_addr = ok_listener.local_addr().expect("应能读取监听地址");
        let ok_server = tokio::spawn(async move {
            let app = axum::Router::new().route(
                paths::CONFIG_APPLY_STATUS,
                get(|| async { axum::Json(minimal_status_json()) }),
            );
            let _ = axum::serve(ok_listener, app).await;
        });

        let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("失败节点端口应绑定成功");
        let bad_addr = bad_listener.local_addr().expect("应能读取监听地址");
        let bad_server = tokio::spawn(async move {
            let app = axum::Router::new().route(
                paths::CONFIG_APPLY_STATUS,
                get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error": "node broken"})),
                    )
                }),
            );
            let _ = axum::serve(bad_listener, app).await;
        });

        let admin_store = Arc::new(MemoryAdminStore::new());
        register_node(&admin_store, "node-a", ok_addr.port()).await;
        register_node(&admin_store, "node-b", bad_addr.port()).await;
        let view =
            NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

        let statuses = view
            .config_apply_status(&NodeSelector::Cluster)
            .await
            .expect("集群状态查询应成功");
        assert_eq!(statuses.len(), 2, "每个目标节点都必须产出一条状态结果");
        assert_eq!(statuses[0].node_id, "node-a");
        assert!(statuses[0].status.is_some());
        assert!(statuses[0].error.is_none());
        assert_eq!(statuses[1].node_id, "node-b");
        assert!(statuses[1].status.is_none());
        assert!(
            statuses[1]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("node broken")),
            "失败节点应保留可读错误原因"
        );

        ok_server.abort();
        bad_server.abort();
    }

    #[tokio::test]
    pub(crate) async fn config_apply_status_bounds_cluster_fanout() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let route_active = active.clone();
        let route_peak = peak.clone();
        let app = axum::Router::new().route(
            paths::CONFIG_APPLY_STATUS,
            get(move || {
                let active = route_active.clone();
                let peak = route_peak.clone();
                async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    axum::Json(minimal_status_json())
                }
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
        for index in 0..24 {
            register_node(&admin_store, &format!("node-{index:02}"), addr.port()).await;
        }
        let view =
            NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");
        let statuses = view
            .config_apply_status(&NodeSelector::Cluster)
            .await
            .expect("集群状态查询应成功");
        assert_eq!(statuses.len(), 24);
        assert!(statuses.iter().all(|node| node.status.is_some()));
        assert!(
            peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_NODE_QUERIES,
            "集群扇出并发不得超过上限 {}，实际 {}",
            MAX_CONCURRENT_NODE_QUERIES,
            peak.load(Ordering::SeqCst)
        );

        server.abort();
    }

    #[tokio::test]
    pub(crate) async fn config_apply_status_caches_and_singleflights_per_selector() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let hits = Arc::new(AtomicUsize::new(0));
        let route_hits = hits.clone();
        let app = axum::Router::new().route(
            paths::CONFIG_APPLY_STATUS,
            get(move || {
                let hits = route_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    axum::Json(minimal_status_json())
                }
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
        register_node(&admin_store, "node-1", addr.port()).await;
        let view =
            NodeRuntimeClient::new(admin_store, String::new().into()).expect("构造远程视图应成功");

        let (first, second) = tokio::join!(
            view.config_apply_status(&NodeSelector::Latest),
            view.config_apply_status(&NodeSelector::Latest)
        );
        assert_eq!(first.expect("并发查询应成功").len(), 1);
        assert_eq!(second.expect("并发查询应成功").len(), 1);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "同选择器并发查询必须由 Singleflight 合并为一次节点扇出"
        );
        view.config_apply_status(&NodeSelector::Latest)
            .await
            .expect("缓存命中查询应成功");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "TTL 内应命中短时状态缓存");

        view.config_apply_status(&NodeSelector::Node("node-1".to_string()))
            .await
            .expect("指定节点查询应成功");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "不同节点选择维度应独立缓存与查询"
        );

        server.abort();
    }

    #[tokio::test]
    async fn join_error_maps_back_to_target_node_id() {
        let mut tasks = JoinSet::new();
        let handle = tasks.spawn(async {
            std::future::pending::<(String, anyhow::Result<serde_json::Value>)>().await
        });
        let task_id = handle.id();
        let mut task_nodes = HashMap::with_capacity(1);
        task_nodes.insert(task_id, "node-cancelled".to_string());
        tasks.abort_all();
        let joined = tasks
            .join_next_with_id()
            .await
            .expect("应取得被取消任务的结果");
        assert!(
            matches!(&joined, Err(error) if error.is_cancelled()),
            "被取消任务必须产出 JoinError"
        );

        let mut results = Vec::with_capacity(1);
        record_join_outcome::<serde_json::Value>(joined, &mut task_nodes, &mut results);
        assert_eq!(results.len(), 1, "任务异常也必须产出对应节点结果");
        assert_eq!(results[0].0, "node-cancelled");
        let error = results[0]
            .1
            .as_ref()
            .expect_err("JoinError 必须映射为节点级错误");
        assert!(error.to_string().contains("节点运行态查询任务异常退出"));
        assert!(task_nodes.is_empty(), "任务 ID 映射应及时清理");
    }
}
