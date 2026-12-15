pub mod cached;
pub mod contracts;
pub mod etcd;
pub mod file;
pub mod handle;
pub mod mysql;
pub mod nacos;

pub use cached::CachedConfigStore;
pub use etcd::{EtcdConfigParams, EtcdConfigStore};
pub use file::FileConfigStore;
pub use handle::ConfigStoreHandle;
pub use mysql::MysqlConfigStore;
pub use nacos::{NacosConfigParams, NacosConfigStore};

use crate::startup::DynamicConfigSpec;
pub use contracts::{
    ChangeMask, ConfigChange, ConfigModify, ConfigNotification, ConfigRuntime, ConfigStore,
    ConfigStoreResult, DiscoveryDiff, Jitter, RetryBackoff, StoreError, decode_json_snapshot,
    decode_json_snapshot_blocking, diff_configs, map_validation_error, parse_yaml_config,
    parse_yaml_config_blocking, serialize_json_config, serialize_yaml_config,
    validate_and_serialize_json_blocking, validate_and_serialize_yaml_blocking,
    validate_dynamic_config, with_timeout,
};
use std::sync::Arc;

impl DynamicConfigSpec {
    /// 根据规格描述构造对应的 [`ConfigStore`] 实例。
    ///
    /// 异步签名：部分实现（如 Nacos）需在构造阶段初始化与服务端的长连接。
    /// 所有官方后端随 crate 固定编译，不存在“配置类型存在但当前构建未启用”的运行期分支。
    pub async fn build(&self) -> ConfigStoreResult<Arc<dyn ConfigRuntime>> {
        let backend = match self {
            DynamicConfigSpec::File { path } => Self::build_file(std::path::Path::new(path))?,
            DynamicConfigSpec::Nacos {
                server_addr,
                namespace,
                group,
                data_id,
                username,
                password,
            } => {
                Self::build_nacos(server_addr, namespace, group, data_id, username, password)
                    .await?
            }
            DynamicConfigSpec::Mysql {
                url,
                tls_sni_servername,
            } => Self::build_mysql(url, tls_sni_servername.as_deref()).await?,
            DynamicConfigSpec::Etcd {
                endpoints,
                key,
                username,
                password,
            } => {
                Self::build_etcd(EtcdConfigParams {
                    endpoints: endpoints.clone(),
                    key: key.clone(),
                    username: username.clone(),
                    password: password
                        .as_ref()
                        .map(|value| value.expose_secret().to_string()),
                })
                .await?
            }
        };
        Ok(CachedConfigStore::new(backend).await?)
    }

    fn build_file(path: &std::path::Path) -> ConfigStoreResult<Arc<dyn ConfigStore>> {
        log::info!("正在初始化本地文件动态配置 [path={}]", path.display());
        Ok(Arc::new(FileConfigStore::new(path)?))
    }

    async fn build_nacos(
        server_addr: &str,
        namespace: &Option<String>,
        group: &Option<String>,
        data_id: &str,
        username: &Option<String>,
        password: &Option<galax_model::secret::SecretString>,
    ) -> ConfigStoreResult<Arc<dyn ConfigStore>> {
        log::info!(
            "正在初始化 Nacos 动态配置 [server_addr={}, data_id={}, group={:?}]",
            server_addr,
            data_id,
            group
        );
        let store = NacosConfigStore::new(NacosConfigParams {
            server_addr: server_addr.to_string(),
            namespace: namespace.clone(),
            group: group.clone(),
            data_id: data_id.to_string(),
            username: username.clone(),
            password: password
                .as_ref()
                .map(|value| value.expose_secret().to_string()),
        })
        .await?;
        Ok(Arc::new(store))
    }

    async fn build_mysql(
        url: &str,
        tls_sni_servername: Option<&str>,
    ) -> ConfigStoreResult<Arc<dyn ConfigStore>> {
        log::info!(
            "正在初始化 MySQL 动态配置 [connection={}, tls_sni={:?}]",
            mysql::mask_mysql_url(url),
            tls_sni_servername
        );
        let store = MysqlConfigStore::with_tls_sni(url, tls_sni_servername).await?;
        Ok(Arc::new(store))
    }

    async fn build_etcd(params: EtcdConfigParams) -> ConfigStoreResult<Arc<dyn ConfigStore>> {
        log::info!(
            "正在初始化 etcd 动态配置 [endpoints={}, key={}, username={:?}]",
            params.endpoints.join(","),
            params.key,
            params.username
        );
        let store = EtcdConfigStore::new(params).await?;
        Ok(Arc::new(store))
    }
}
