//! 网关节点本地运行时视图（直接访问同进程 Gateway 运行时）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;

use galax_config::ConfigRuntime;
use galax_core::Gateway;
use galax_discovery::DiscoveryClient;
use galax_model::{DynamicConfig, RuntimeConfig, UpstreamProtocol};

use galax_console_contracts::{
    McpRuntimeStatus, NodeSelector, RuntimeView, ServiceInstanceSummary, ServiceNameItem,
    ServiceSummary, SystemInfo, SystemMetrics,
};

use crate::metrics::build_system_metrics;
use crate::process_metrics::register_process_collector;

/// 服务列表短时快照 TTL：吸收短时间内多次刷新或并发打开服务页带来的 N+1 注册中心探测。
const SERVICE_LIST_CACHE_TTL: Duration = Duration::from_secs(2);
/// 运行指标短时快照 TTL：吸收前端多标签页或并发轮询造成的重复 Prometheus 采集。
const METRICS_SNAPSHOT_TTL: Duration = Duration::from_secs(1);

type ServiceListSnapshot = (Instant, Arc<Vec<ServiceSummary>>);
type MetricsSnapshot = (Instant, SystemMetrics);

/// 本地运行时只读视图。
pub struct LocalRuntimeView {
    runtime: Arc<Gateway>,
    config_store: Arc<dyn ConfigRuntime>,
    system_info: Arc<SystemInfo>,
    extra_metrics: Option<Arc<dyn Fn() -> Vec<prometheus::proto::MetricFamily> + Send + Sync>>,
    metrics_cache: Mutex<Option<MetricsSnapshot>>,
    service_cache: Arc<Mutex<Option<ServiceListSnapshot>>>,
}

impl LocalRuntimeView {
    /// 构造本地运行时视图；进程级指标采集器会在此惰性注册一次。
    pub fn new(
        runtime: Arc<Gateway>,
        config_store: Arc<dyn ConfigRuntime>,
        system_info: Arc<SystemInfo>,
    ) -> Self {
        register_process_collector();
        Self {
            runtime,
            config_store,
            system_info,
            extra_metrics: None,
            metrics_cache: Mutex::new(None),
            service_cache: Arc::new(Mutex::new(None)),
        }
    }

    /// 附加额外的 Prometheus 指标来源（嵌入式控制台用于合并控制台实例级指标）。
    pub fn with_extra_metrics<F>(mut self, source: F) -> Self
    where
        F: Fn() -> Vec<prometheus::proto::MetricFamily> + Send + Sync + 'static,
    {
        self.extra_metrics = Some(Arc::new(source));
        self
    }

    async fn load_config(&self) -> anyhow::Result<Arc<DynamicConfig>> {
        Ok(self.config_store.snapshot())
    }
}

#[async_trait]
impl RuntimeView for LocalRuntimeView {
    async fn system_info(&self, _selector: &NodeSelector) -> anyhow::Result<SystemInfo> {
        Ok((*self.system_info).clone())
    }

    async fn metrics(&self, _selector: &NodeSelector) -> anyhow::Result<SystemMetrics> {
        {
            let guard = self.metrics_cache.lock();
            if let Some((captured_at, metrics)) = guard.as_ref()
                && captured_at.elapsed() < METRICS_SNAPSHOT_TTL
            {
                return Ok(metrics.clone());
            }
        }
        let runtime = self.runtime.clone();
        let config_store = self.config_store.clone();
        let extra_metrics = self.extra_metrics.clone();
        let metrics = tokio::task::spawn_blocking(move || {
            let mut metric_families = prometheus::gather();
            metric_families.extend(runtime.metric_families());
            metric_families.extend(config_store.metric_families());
            if let Some(source) = extra_metrics {
                metric_families.extend(source());
            }
            build_system_metrics(metric_families)
        })
        .await
        .map_err(|error| anyhow::anyhow!("采集运行监控指标任务异常退出: {error}"))?;
        *self.metrics_cache.lock() = Some((Instant::now(), metrics.clone()));
        Ok(metrics)
    }

    async fn service_names(
        &self,
        _selector: &NodeSelector,
    ) -> anyhow::Result<Vec<ServiceNameItem>> {
        let services_with_source = self
            .runtime
            .discovery_client()
            .get_services_with_source()
            .await?;
        let mut items: Vec<ServiceNameItem> = services_with_source
            .into_iter()
            .map(|(name, service_type)| ServiceNameItem { name, service_type })
            .collect();
        items.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(items)
    }

    async fn services(
        &self,
        _selector: &NodeSelector,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>> {
        let cached = if !force_refresh {
            let guard = self.service_cache.lock();
            guard.as_ref().and_then(|(captured_at, snapshot)| {
                (captured_at.elapsed() < SERVICE_LIST_CACHE_TTL).then(|| Arc::clone(snapshot))
            })
        } else {
            None
        };

        let all_services = if let Some(snapshot) = cached {
            snapshot
        } else {
            let discovery_client = self.runtime.discovery_client();
            let services_with_source = discovery_client.get_services_with_source().await?;
            let mut services_list: Vec<(String, String)> =
                services_with_source.into_iter().collect();
            services_list.sort_by(|left, right| left.0.cmp(&right.0));

            let active_balancers = self.runtime.active_balancers();
            let dynamic_config = self.load_config().await?;
            let query_results = query_instances(discovery_client, services_list).await;

            let mut services = Vec::with_capacity(query_results.len());
            for (service_name, source_type, instances) in query_results {
                services.push(build_service_summary(
                    service_name,
                    source_type,
                    instances,
                    &active_balancers,
                    &dynamic_config,
                ));
            }
            let snapshot = Arc::new(services);
            *self.service_cache.lock() = Some((Instant::now(), Arc::clone(&snapshot)));
            snapshot
        };

        let filter = keyword.map(str::trim).filter(|kw| !kw.is_empty());
        if let Some(kw) = filter {
            let lower = kw.to_ascii_lowercase();
            Ok(all_services
                .iter()
                .filter(|item| {
                    item.name.to_ascii_lowercase().contains(&lower)
                        || item.service_type.to_ascii_lowercase().contains(&lower)
                        || item.namespace.to_ascii_lowercase().contains(&lower)
                })
                .cloned()
                .collect())
        } else {
            Ok((*all_services).clone())
        }
    }

    async fn discovery_active_ids(
        &self,
        _selector: &NodeSelector,
    ) -> anyhow::Result<HashSet<String>> {
        Ok(self
            .runtime
            .discovery_client()
            .client_ids()
            .into_iter()
            .collect())
    }

    async fn mcp_runtime_statuses(
        &self,
        _selector: &NodeSelector,
    ) -> anyhow::Result<Vec<McpRuntimeStatus>> {
        let mcp = self.runtime.mcp_snapshot();
        Ok(mcp
            .registry()
            .services_map()
            .iter()
            .map(|(service_id, runtime)| McpRuntimeStatus {
                service_id: service_id.clone(),
                tool_count: runtime.tools_count(),
                enabled: runtime.enabled,
            })
            .collect())
    }

    async fn mcp_tools(
        &self,
        _selector: &NodeSelector,
        service_id: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let mcp = self.runtime.mcp_snapshot();
        let Some(runtime) = mcp.registry().services_map().get(service_id) else {
            return Ok(serde_json::Value::Array(Vec::new()));
        };
        let tools = runtime
            .tool_raw_values()
            .iter()
            .map(|raw| {
                serde_json::from_str::<serde_json::Value>(raw.get())
                    .unwrap_or(serde_json::Value::Null)
            })
            .collect();
        Ok(serde_json::Value::Array(tools))
    }
}

async fn query_instances(
    client: Arc<dyn DiscoveryClient>,
    services: Vec<(String, String)>,
) -> Vec<(String, String, Vec<galax_discovery::ServiceInstance>)> {
    const MAX_CONCURRENT_INSTANCE_QUERIES: usize = 16;
    let mut tasks = tokio::task::JoinSet::new();
    let mut results = Vec::with_capacity(services.len());
    for (service_name, source_type) in services {
        while tasks.len() >= MAX_CONCURRENT_INSTANCE_QUERIES
            && let Some(Ok(item)) = tasks.join_next().await
        {
            results.push(item);
        }
        let client = client.clone();
        tasks.spawn(async move {
            let instances = match client.get_instances(&service_name).await {
                Ok(instances) => instances,
                Err(error) => {
                    log::warn!("查询服务 [{}] 实例失败: {:?}", service_name, error);
                    Vec::new()
                }
            };
            (service_name, source_type, instances)
        });
    }
    while let Some(result) = tasks.join_next().await {
        if let Ok(item) = result {
            results.push(item);
        }
    }
    results.sort_by(|left, right| left.0.cmp(&right.0));
    results
}

fn build_service_summary(
    service_name: String,
    source_type: String,
    instances: Vec<galax_discovery::ServiceInstance>,
    active_balancers: &HashMap<String, Arc<galax_lb::ServiceLoadBalancer>>,
    config: &RuntimeConfig,
) -> ServiceSummary {
    let healthy_ids: HashSet<String> = active_balancers
        .get(&service_name)
        .map(|lb| {
            lb.healthy_instances()
                .iter()
                .map(|instance| instance.instance_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let has_lb = active_balancers.contains_key(&service_name);
    let endpoints = instances
        .iter()
        .map(|instance| format!("{}:{}", instance.ip, instance.port))
        .collect();
    let service_config = config.services.get(&service_name);
    let protocol = match service_config.map(|cfg| cfg.protocol).unwrap_or_default() {
        UpstreamProtocol::Http => "HTTP",
        UpstreamProtocol::Http2 => "HTTP/2",
        UpstreamProtocol::WebSocket => "WebSocket",
    };
    let instance_summaries = instances
        .iter()
        .map(|instance| ServiceInstanceSummary {
            ip: instance.ip.clone(),
            port: instance.port,
            weight: instance.weight,
            healthy: !has_lb || healthy_ids.contains(&instance.instance_id),
            protocol: protocol.to_string(),
            metadata: instance.metadata.clone(),
        })
        .collect();
    let namespace = instances
        .iter()
        .find_map(|instance| {
            instance
                .metadata
                .get("namespace")
                .or_else(|| instance.metadata.get("nacos.namespace"))
                .filter(|value| !value.trim().is_empty())
                .cloned()
        })
        .unwrap_or_else(|| "default".to_string());
    ServiceSummary {
        port: instances
            .first()
            .map(|instance| instance.port)
            .unwrap_or(80),
        name: service_name,
        namespace,
        service_type: source_type,
        endpoints,
        instances: instance_summaries,
        config: service_config.cloned().unwrap_or_default(),
    }
}
