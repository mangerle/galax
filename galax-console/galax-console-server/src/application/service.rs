use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;

use galax_config::{ConfigStore, ConfigStoreResult};
use galax_discovery::DiscoveryClient;
use galax_model::{
    HealthCheckConfig, LbPolicy, RuntimeConfig, ServiceConfig, TimeoutConfig, UpstreamProtocol,
};
use galax_runtime_api::RuntimeReadModel;

use super::load_config_snapshot;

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

/// 服务聚合展示数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceSummary {
    pub(crate) name: String,
    pub(crate) port: u16,
    pub(crate) namespace: &'static str,
    pub(crate) service_type: String,
    pub(crate) endpoints: Vec<String>,
    pub(crate) instances: Vec<ServiceInstanceSummary>,
    pub(crate) lb_policy: LbPolicy,
    pub(crate) protocol: UpstreamProtocol,
    pub(crate) tls: bool,
    pub(crate) health_check: Option<HealthCheckConfig>,
    pub(crate) timeout: Option<TimeoutConfig>,
}

/// 服务查询与配置应用服务。
#[derive(Clone)]
pub(crate) struct ServiceApplication {
    runtime: Arc<dyn RuntimeReadModel>,
    store: Arc<dyn ConfigStore>,
}

impl ServiceApplication {
    pub(crate) fn new(runtime: Arc<dyn RuntimeReadModel>, store: Arc<dyn ConfigStore>) -> Self {
        Self { runtime, store }
    }

    pub(crate) async fn update(
        &self,
        service_name: &str,
        service: ServiceConfig,
    ) -> ConfigStoreResult<()> {
        let service_name_for_modify = service_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                config.services.insert(service_name_for_modify, service);
                Ok(())
            }))
            .await?;
        log::info!("成功更新服务 [{}] 的负载均衡配置", service_name);
        Ok(())
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<ServiceSummary>> {
        let discovery_client = self.runtime.discovery_client();
        let services_with_source = discovery_client.get_services_with_source().await?;
        let mut services_list: Vec<(String, String)> = services_with_source.into_iter().collect();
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
        Ok(services)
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
    let instance_summaries = instances
        .iter()
        .map(|instance| ServiceInstanceSummary {
            ip: instance.ip.clone(),
            port: instance.port,
            weight: instance.weight,
            healthy: !has_lb || healthy_ids.contains(&instance.instance_id),
            protocol: "HTTP",
            metadata: instance.metadata.clone(),
        })
        .collect();
    let service_config = config.services.get(&service_name);
    ServiceSummary {
        port: instances
            .first()
            .map(|instance| instance.port)
            .unwrap_or(80),
        name: service_name,
        namespace: "default",
        service_type: source_type,
        endpoints,
        instances: instance_summaries,
        lb_policy: service_config
            .map(|service| service.lb_policy)
            .unwrap_or(LbPolicy::RoundRobin),
        protocol: service_config
            .map(|service| service.protocol)
            .unwrap_or(UpstreamProtocol::Http),
        tls: service_config.is_some_and(|service| service.tls),
        health_check: service_config.and_then(|service| service.health_check.clone()),
        timeout: service_config.and_then(|service| service.timeout.clone()),
    }
}
