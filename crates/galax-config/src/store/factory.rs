//! 动态配置规格到具体持久化后端与变更源的装配工厂。

use std::sync::Arc;

use crate::startup::DynamicConfigSpec;

use super::cached::CachedConfigStore;
use super::change::{ConfigChangeSource, PollPolicy, PollingSource};
use super::contracts::{ConfigBackend, ConfigRuntime, ConfigStoreResult, StoreError};
use super::etcd::{EtcdConfigParams, EtcdConfigStore};
use super::file::FileConfigStore;
use super::kubernetes::{KubernetesGatewayParams, KubernetesGatewayStore, KubernetesWatchSource};
use super::mysql::{self, MysqlConfigStore};
use super::nacos::{NacosConfigParams, NacosConfigStore};

impl DynamicConfigSpec {
    /// 根据规格描述构造对应的 [`ConfigRuntime`] 实例（装配持久化后端与变更源）。
    ///
    /// 异步签名：部分实现（如 Nacos）需在构造阶段初始化与服务端的长连接。
    /// 所有官方后端随 crate 固定编译，不存在“配置类型存在但当前构建未启用”的运行期分支。
    pub async fn build(&self) -> ConfigStoreResult<Arc<dyn ConfigRuntime>> {
        let (backend, source): (Arc<dyn ConfigBackend>, Arc<dyn ConfigChangeSource>) = match self {
            DynamicConfigSpec::File { path } => {
                let path = std::path::PathBuf::from(path);
                log::info!("正在初始化本地文件动态配置 [path={}]", path.display());
                let backend_path = path.clone();
                let backend =
                    tokio::task::spawn_blocking(move || FileConfigStore::new(backend_path))
                        .await
                        .map_err(|error| {
                            StoreError::from_anyhow("构造文件配置仓库任务 join 失败", error.into())
                        })??;
                let source = backend.change_source();
                (Arc::new(backend), Arc::new(source))
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                namespace,
                group,
                data_id,
                username,
                password,
            } => {
                log::info!(
                    "正在初始化 Nacos 动态配置 [server_addr={}, data_id={}, group={:?}]",
                    server_addr,
                    data_id,
                    group
                );
                let backend = Arc::new(
                    NacosConfigStore::new(NacosConfigParams {
                        server_addr: server_addr.to_string(),
                        namespace: namespace.clone(),
                        group: group.clone(),
                        data_id: data_id.to_string(),
                        username: username.clone(),
                        password: password
                            .as_ref()
                            .map(|value| value.expose_secret().to_string()),
                    })
                    .await?,
                );
                let source = Arc::new(backend.change_source());
                (backend, source)
            }
            DynamicConfigSpec::Mysql {
                url,
                tls_sni_servername,
                poll,
            } => {
                log::info!(
                    "正在初始化 MySQL 动态配置 [connection={}, tls_sni={:?}, poll={:?}]",
                    mysql::mask_mysql_url(url),
                    tls_sni_servername,
                    poll
                );
                let backend = Arc::new(
                    MysqlConfigStore::with_tls_sni(url, tls_sni_servername.as_deref()).await?,
                );
                let source = Arc::new(PollingSource::new(backend.clone(), PollPolicy::from(poll)));
                (backend, source)
            }
            DynamicConfigSpec::Etcd {
                endpoints,
                key,
                username,
                password,
            } => {
                let params = EtcdConfigParams {
                    endpoints: endpoints.clone(),
                    key: key.clone(),
                    username: username.clone(),
                    password: password
                        .as_ref()
                        .map(|value| value.expose_secret().to_string()),
                };
                log::info!(
                    "正在初始化 etcd 动态配置 [endpoints={}, key={}, username={:?}]",
                    params.endpoints.join(","),
                    params.key,
                    params.username
                );
                let backend = Arc::new(EtcdConfigStore::new(params).await?);
                let source = Arc::new(backend.change_source());
                (backend, source)
            }
            DynamicConfigSpec::Kubernetes {
                namespace,
                gateway_class_name,
                gateway_name,
                api_server,
                bearer_token,
                ca_cert_path,
                insecure_skip_tls_verify,
                auto_register_discovery,
                poll,
            } => {
                log::info!(
                    "正在初始化 Kubernetes Gateway API 动态配置 [namespace={:?}, class={}, gateway={:?}, auto_discovery={}, poll={:?}]",
                    namespace,
                    gateway_class_name,
                    gateway_name,
                    auto_register_discovery,
                    poll
                );
                let backend = Arc::new(
                    KubernetesGatewayStore::new(KubernetesGatewayParams {
                        namespace: namespace.clone(),
                        gateway_class_name: gateway_class_name.clone(),
                        gateway_name: gateway_name.clone(),
                        api_server: api_server.clone(),
                        bearer_token: bearer_token.clone(),
                        ca_cert_path: ca_cert_path.clone(),
                        insecure_skip_tls_verify: *insecure_skip_tls_verify,
                        auto_register_discovery: *auto_register_discovery,
                    })
                    .await?,
                );
                let poll_policy = PollPolicy::from(poll);
                let source = Arc::new(KubernetesWatchSource::new(
                    backend.clone(),
                    poll_policy.interval,
                ));
                (backend, source)
            }
        };
        let store = CachedConfigStore::new(backend, source).await?;
        Ok(store)
    }
}
