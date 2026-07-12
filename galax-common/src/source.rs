use crate::config::DynamicConfig;
use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::watch;

/// 动态配置源抽象。
#[async_trait]
pub trait ConfigSource: Send + Sync {
    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> Result<DynamicConfig>;

    /// 启动后台变更监听,返回配置推送通道的接收端。
    async fn watch(&self) -> Result<watch::Receiver<DynamicConfig>>;

    /// 将更新后的完整动态配置持久化写回到配置源。
    async fn save_config(&self, _config: &DynamicConfig) -> Result<()> {
        anyhow::bail!("当前配置源不支持写入操作")
    }
}
