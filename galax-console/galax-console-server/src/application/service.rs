use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_core::Gateway;
use galax_discovery::DiscoveryClient;
use galax_model::{RuntimeConfig, ServiceConfig, UpstreamProtocol, validate_service_entity};

use super::load_config_snapshot;

/// 服务列表短时快照 TTL：吸收短时间内多次刷新或并发打开服务页带来的 N+1 注册中心探测。
const SERVICE_LIST_CACHE_TTL: Duration = Duration::from_secs(2);

/// 轻量服务名称条目（供路由与 MCP 表单下拉选择使用，不触发全量实例探测）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceNameItem {
    pub(crate) name: String,
    pub(crate) service_type: String,
}

/// 服务实例展示数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceInstanceSummary {
    pub(crate) ip: String,
    pub(crate) port: u16,
    pub(crate) weight: u32,
    pub(crate) healthy: bool,
    pub(crate) protocol: &'static str,
    pub(crate) metadata: HashMap<String, String>,
}

/// 服务聚合展示数据（通过 `#[serde(flatten)]` 直接复用 `galax_model::ServiceConfig`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceSummary {
    pub(crate) name: String,
    pub(crate) port: u16,
    pub(crate) namespace: String,
    pub(crate) service_type: String,
    pub(crate) endpoints: Vec<String>,
    pub(crate) instances: Vec<ServiceInstanceSummary>,
    #[serde(flatten)]
    pub(crate) config: ServiceConfig,
}

type ServiceListSnapshot = (Instant, Arc<Vec<ServiceSummary>>);

/// 服务查询与配置应用服务。
#[derive(Clone)]
pub(crate) struct ServiceApplication {
    runtime: Arc<Gateway>,
    store: Arc<dyn ConfigStore>,
    list_cache: Arc<Mutex<Option<ServiceListSnapshot>>>,
}

impl ServiceApplication {
    pub(crate) fn new(runtime: Arc<Gateway>, store: Arc<dyn ConfigStore>) -> Self {
        Self {
            runtime,
            store,
            list_cache: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) async fn update(
        &self,
        service_name: &str,
        service: ServiceConfig,
    ) -> ConfigStoreResult<()> {
        validate_service_entity(service_name, &service)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
        let service_name_for_modify = service_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                config.services.insert(service_name_for_modify, service);
                Ok(())
            }))
            .await?;
        *self.list_cache.lock() = None;
        log::info!("成功更新服务 [{}] 的负载均衡配置", service_name);
        Ok(())
    }

    /// 清理指定服务名的自定义服务级配置（用于移除不再存在服务的孤儿配置，回归默认策略）。
    pub(crate) async fn delete_config(&self, service_name: &str) -> ConfigStoreResult<()> {
        let target = service_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                if config.services.remove(&target).is_none() {
                    return Err(StoreError::NotFound(format!(
                        "未找到服务 [{target}] 的自定义配置"
                    ))
                    .into());
                }
                Ok(())
            }))
            .await?;
        *self.list_cache.lock() = None;
        log::info!("成功清理服务 [{}] 的自定义配置", service_name);
        Ok(())
    }

    /// 仅返回服务名称与发现源类型，避免路由/MCP 表单页面拉取全量实例。
    pub(crate) async fn list_names(&self) -> anyhow::Result<Vec<ServiceNameItem>> {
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

    pub(crate) async fn list(
        &self,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>> {
        let cached = if !force_refresh {
            let guard = self.list_cache.lock();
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
            let dynamic_config = load_config_snapshot(&self.store).await?;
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
            *self.list_cache.lock() = Some((Instant::now(), Arc::clone(&snapshot)));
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
}

async fn query_instances(
    client: Arc<dyn galax_discovery::DiscoveryClient>,
    services: Vec<(String, String)>,
) -> Vec<(String, String, Vec<galax_discovery::ServiceInstance>)> {
    const MAX_CONCURRENT_INSTANCE_QUERIES: usize = 16;
    let mut tasks = tokio::task::JoinSet::new();
    let mut results = Vec::with_capacity(services.len());
    for (service_name, source_type) in services {
        while tasks.len() >= MAX_CONCURRENT_INSTANCE_QUERIES {
            if let Some(Ok(item)) = tasks.join_next().await {
                results.push(item);
            }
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
            protocol,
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
