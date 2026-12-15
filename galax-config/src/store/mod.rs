pub mod cached;
pub mod change;
pub mod contracts;
pub mod etcd;
pub mod file;
pub mod handle;
pub mod mysql;
pub mod nacos;

pub use cached::CachedConfigStore;
pub use change::{
    ChangeEmitter, ChangeSubscription, ConfigChangeSource, PollPolicy, PollingSource,
    RevisionedBackend,
};
pub use contracts::{
    ChangeMask, ConfigBackend, ConfigChange, ConfigModify, ConfigNotification, ConfigRevision,
    ConfigRuntime, ConfigStoreResult, ConfigView, DiscoveryDiff, Jitter, RetryBackoff, StoreError,
    VersionedConfig, decode_json_snapshot, decode_json_snapshot_blocking, diff_configs,
    map_validation_error, parse_dynamic_config_blocking, serialize_json_config,
    serialize_yaml_config, validate_and_serialize_json_blocking,
    validate_and_serialize_yaml_blocking, validate_dynamic_config, with_timeout,
};
pub use etcd::{EtcdChangeSource, EtcdConfigParams, EtcdConfigStore};
pub use file::{FileChangeSource, FileConfigStore};
pub use handle::ConfigViewHandle;
pub use mysql::MysqlConfigStore;
pub use nacos::{NacosChangeSource, NacosConfigParams, NacosConfigStore};

use std::sync::Arc;

use crate::startup::DynamicConfigSpec;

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
        };
        let store = CachedConfigStore::new(backend, source).await?;
        Ok(store)
    }
}
