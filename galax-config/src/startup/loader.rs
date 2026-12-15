use super::models::{ConsoleServerConfig, GatewayConfig};
use anyhow::Context;
use std::fs::File;

impl GatewayConfig {
    /// 从 YAML 字符串解析并校验网关启动配置（避免热更新已读盘后二次同步打开文件）。
    ///
    /// # Errors
    /// YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_str(content: &str, source_label: &str) -> anyhow::Result<Self> {
        let config: Self = yaml_serde::from_str(content)
            .with_context(|| format!("解析配置文件 {} 失败", source_label))?;
        config
            .validate()
            .with_context(|| format!("配置文件 {} 语义校验失败", source_label))?;
        Ok(config)
    }

    /// 从指定路径加载并校验网关启动配置。
    pub fn load_from_path(config_path: &str) -> anyhow::Result<Self> {
        let file = File::open(config_path)
            .with_context(|| format!("打开配置文件 {} 失败", config_path))?;
        let config: Self = yaml_serde::from_reader(file)
            .with_context(|| format!("解析配置文件 {} 失败", config_path))?;
        config
            .validate()
            .with_context(|| format!("配置文件 {} 语义校验失败", config_path))?;
        Ok(config)
    }
}

impl ConsoleServerConfig {
    /// 从 YAML 字符串解析并校验独立管理端启动配置。
    ///
    /// # Errors
    /// YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_str(content: &str, source_label: &str) -> anyhow::Result<Self> {
        let config: Self = yaml_serde::from_str(content)
            .with_context(|| format!("解析管理端配置文件 {} 失败", source_label))?;
        config
            .validate()
            .with_context(|| format!("管理端配置文件 {} 语义校验失败", source_label))?;
        Ok(config)
    }

    /// 从指定路径加载并校验独立管理端启动配置。
    pub fn load_from_path(config_path: &str) -> anyhow::Result<Self> {
        let file = File::open(config_path)
            .with_context(|| format!("打开管理端配置文件 {} 失败", config_path))?;
        let config: Self = yaml_serde::from_reader(file)
            .with_context(|| format!("解析管理端配置文件 {} 失败", config_path))?;
        config
            .validate()
            .with_context(|| format!("管理端配置文件 {} 语义校验失败", config_path))?;
        Ok(config)
    }
}
