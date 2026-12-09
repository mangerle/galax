pub mod cached;
pub mod contracts;
pub mod file;
pub mod mysql;
pub mod nacos;

pub use cached::CachedConfigStore;
pub use file::FileConfigStore;
pub use mysql::MysqlConfigStore;
pub use nacos::{NacosConfigParams, NacosConfigStore};

use crate::startup::DynamicConfigSpec;
pub use contracts::{
    ChangeMask, ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, DiscoveryDiff,
    StoreError, diff_configs, map_validation_error, validate_dynamic_config,
};
use std::sync::Arc;

impl DynamicConfigSpec {
    /// 根据规格描述构造对应的 [`ConfigStore`] 实例。
    ///
    /// 异步签名:部分实现(如 Nacos)需在构造阶段初始化与服务端的长连接。
    /// File 后端构造时会校验父目录存在性并启动 watcher 线程,
    /// 因此也可能返回错误(如父目录缺失)。
    ///
    /// 新增配置后端(如 `MySQL`/`Etcd`)只需在本 match 增加一处分支,
    /// 不必改动 `startup` 模块的数据定义;配置源类型集中在此处 switch,便于审阅与维护。
    pub async fn build(&self) -> anyhow::Result<Arc<dyn ConfigStore>> {
        let backend: Arc<dyn ConfigStore> = match self {
            DynamicConfigSpec::File { path } => {
                log::info!("正在初始化本地文件动态配置 [path={}]", path);
                Arc::new(FileConfigStore::new(path)?)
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
                let store = NacosConfigStore::new(NacosConfigParams {
                    server_addr: server_addr.clone(),
                    namespace: namespace.clone(),
                    group: group.clone(),
                    data_id: data_id.clone(),
                    username: username.clone(),
                    password: password
                        .as_ref()
                        .map(|value| value.expose_secret().to_string()),
                })
                .await?;
                Arc::new(store)
            }
            DynamicConfigSpec::Mysql { url } => {
                log::info!(
                    "正在初始化 MySQL 动态配置 [connection={}]",
                    mysql::mask_mysql_url(url)
                );
                let store = MysqlConfigStore::new(url).await?;
                Arc::new(store)
            }
        };
        Ok(CachedConfigStore::new(backend).await?)
    }
}
