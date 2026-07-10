pub mod file;
pub mod nacos;

pub use file::FileConfigSource;
pub use nacos::NacosConfigSource;

use std::sync::Arc;
pub use galax_common::ConfigSource;
use crate::startup::DynamicConfigSpec;

impl DynamicConfigSpec {
    /// 根据规格描述构造对应的 [`ConfigSource`] 实例。
    ///
    /// 异步签名:部分实现(如 Nacos)需在构造阶段初始化与服务端的长连接。
    ///
    /// 新增配置源(如 `Etcd`)只需在本 match 增加一处分支,不必改动 `startup` 模块
    /// 的数据定义;配置源类型集中在此处 switch,便于审阅与维护。
    pub async fn build(&self) -> anyhow::Result<Arc<dyn ConfigSource>> {
        match self {
            DynamicConfigSpec::File { path } => {
                log::info!("正在初始化本地文件动态配置源,配置文件路径:{}", path);
                Ok(Arc::new(FileConfigSource::new(path)) as Arc<dyn ConfigSource>)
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
                    "正在初始化 Nacos 动态配置源:地址={}, data_id={}, group={:?}",
                    server_addr,
                    data_id,
                    group
                );
                let source = NacosConfigSource::new(
                    server_addr.clone(),
                    namespace.clone(),
                    group.clone(),
                    data_id.clone(),
                    username.clone(),
                    password.clone(),
                )
                .await?;
                Ok(Arc::new(source) as Arc<dyn ConfigSource>)
            }
        }
    }
}
