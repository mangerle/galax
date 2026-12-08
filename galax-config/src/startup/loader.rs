use super::models::GatewayConfig;
use anyhow::Context;
use std::fs::File;

impl GatewayConfig {
    /// 从指定路径加载并校验启动配置。
    pub fn load_from_path(config_path: &str) -> anyhow::Result<Self> {
        let file = File::open(config_path)
            .with_context(|| format!("打开配置文件 {} 失败", config_path))?;
        let config: Self = serde_yaml::from_reader(file)
            .with_context(|| format!("解析配置文件 {} 失败", config_path))?;
        config
            .validate()
            .with_context(|| format!("配置文件 {} 语义校验失败", config_path))?;

        Ok(config)
    }
}
