//! 服务发现客户端构造：从 [`DiscoveryConfig`] 构造对应的 [`DiscoveryClient`] 实现。

use crate::client::DiscoveryClient;
use crate::{
    DiscoveryResult, DnsDiscoveryClient, EurekaDiscoveryClient, KubernetesDiscoveryClient,
    NacosDiscoveryClient, StaticDiscoveryClient,
};
use galax_model::DiscoveryConfig;
use std::sync::Arc;

/// 从单个 [`DiscoveryConfig`] 构造对应的 discovery client。
///
/// 所有官方发现后端随 crate 固定编译，不存在“配置类型存在但当前构建未启用”的
/// 运行期分支。`id` 为空时按类型兜底生成，保证运行期可定位。
pub async fn build_discovery_client_from_config(
    config: &DiscoveryConfig,
) -> DiscoveryResult<Arc<dyn DiscoveryClient>> {
    let mut config = config.clone();
    config.ensure_id();
    config.ensure_instances();
    let client_id = config.id().to_string();
    match &config {
        DiscoveryConfig::Static { services, .. } => {
            log::info!(
                "构造静态发现客户端(id={}, 服务数={})",
                client_id,
                services.len()
            );
            Ok(
                Arc::new(StaticDiscoveryClient::new(client_id, services.clone()))
                    as Arc<dyn DiscoveryClient>,
            )
        }
        DiscoveryConfig::Nacos {
            server_addr,
            namespace,
            group,
            username,
            password,
            ..
        } => {
            log::info!(
                "构造 Nacos 发现客户端(id={}, server_addr={}, namespace={}, group={}, 认证={})",
                client_id,
                server_addr,
                namespace.as_deref().unwrap_or("public"),
                group
                    .as_deref()
                    .unwrap_or(galax_model::nacos::DEFAULT_GROUP),
                username.is_some()
            );
            let client = NacosDiscoveryClient::new(crate::NacosDiscoveryParams {
                id: client_id,
                server_addr: server_addr.clone(),
                namespace: namespace.clone(),
                group_name: group.clone(),
                username: username.clone(),
                password: password
                    .as_ref()
                    .map(|value| value.expose_secret().to_string()),
            });
            Ok(Arc::new(client) as Arc<dyn DiscoveryClient>)
        }
        DiscoveryConfig::Dns {
            service_name,
            domain,
            port,
            resolve_interval_secs,
            ip_version,
            ..
        } => {
            log::info!(
                "构造 DNS 发现客户端(id={}, service={}, domain={}, port={:?}, resolve_interval={}s, ip_version={})",
                client_id,
                service_name,
                domain,
                port,
                resolve_interval_secs,
                ip_version
            );
            let client = DnsDiscoveryClient::new(crate::DnsDiscoveryParams {
                id: client_id,
                service_name: service_name.clone(),
                domain: domain.clone(),
                port: *port,
                resolve_interval_secs: *resolve_interval_secs,
                ip_version: *ip_version,
            })
            .await;
            Ok(Arc::new(client) as Arc<dyn DiscoveryClient>)
        }
        DiscoveryConfig::Eureka {
            service_urls,
            refresh_interval_secs,
            username,
            password,
            ..
        } => {
            log::info!(
                "构造 Eureka 发现客户端(id={}, service_urls={:?}, refresh_interval={}s, 认证={})",
                client_id,
                service_urls,
                refresh_interval_secs,
                username.is_some()
            );
            let client = EurekaDiscoveryClient::new(crate::EurekaDiscoveryParams {
                id: client_id,
                service_urls: service_urls.clone(),
                refresh_interval_secs: *refresh_interval_secs,
                username: username.clone(),
                password: password
                    .as_ref()
                    .map(|value| value.expose_secret().to_string()),
            })
            .await?;
            Ok(Arc::new(client) as Arc<dyn DiscoveryClient>)
        }
        DiscoveryConfig::Kubernetes {
            namespace,
            label_selector,
            api_server,
            bearer_token,
            ca_cert_path,
            insecure_skip_tls_verify,
            refresh_interval_secs,
            ..
        } => {
            log::info!(
                "构造 Kubernetes EndpointSlice 发现客户端(id={}, namespace={:?}, label_selector={:?}, api_server={:?}, refresh_interval={}s)",
                client_id,
                namespace,
                label_selector,
                api_server,
                refresh_interval_secs
            );
            let client = KubernetesDiscoveryClient::new(crate::KubernetesDiscoveryParams {
                id: client_id,
                namespace: namespace.clone(),
                label_selector: label_selector.clone(),
                api_server: api_server.clone(),
                bearer_token: bearer_token
                    .as_ref()
                    .map(|value| value.expose_secret().to_string()),
                ca_cert_path: ca_cert_path.clone(),
                insecure_skip_tls_verify: *insecure_skip_tls_verify,
                refresh_interval_secs: *refresh_interval_secs,
            })
            .await?;
            Ok(Arc::new(client) as Arc<dyn DiscoveryClient>)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::DiscoveryQuery;
    use galax_model::{DiscoveryConfig, ServiceInstance};
    use std::collections::HashMap;
    fn inst(id: &str, ip: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "order".to_string(),
            ip: ip.to_string(),
            port,
            weight: 100,
            metadata: HashMap::new(),
            sni_host: None,
        }
    }

    #[tokio::test]
    async fn build_static_client() {
        let mut services = HashMap::new();
        services.insert("order".to_string(), vec![inst("1", "10.0.0.1", 8080)]);
        let config = DiscoveryConfig::Static {
            id: "s1".to_string(),
            enabled: true,
            services,
        };
        let client = build_discovery_client_from_config(&config).await.unwrap();
        assert_eq!(client.client_id(), "s1");
        assert_eq!(client.client_name(), "Static");
        let insts = client.get_instances("order").await.unwrap();
        assert_eq!(insts.len(), 1);
    }

    #[tokio::test]
    async fn build_static_ensures_id_when_empty() {
        // id 为空时 ensure_id 兜底生成(空 services -> "static-")
        let config = DiscoveryConfig::Static {
            id: String::new(),
            enabled: true,
            services: HashMap::new(),
        };
        let client = build_discovery_client_from_config(&config).await.unwrap();
        assert_eq!(client.client_id(), "static-");
    }

    #[tokio::test]
    async fn build_eureka_client() {
        let config = DiscoveryConfig::Eureka {
            id: "e1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 5,
            username: None,
            password: None,
        };
        let client = build_discovery_client_from_config(&config).await.unwrap();
        assert_eq!(client.client_id(), "e1");
        assert_eq!(client.client_name(), "Eureka");
    }
}
