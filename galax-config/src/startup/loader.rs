use std::fs;

use anyhow::Context;
use serde::de::DeserializeOwned;

use super::models::{ConsoleServerConfig, GatewayConfig};

/// 从 YAML 文本反序列化配置并执行统一语义校验。
fn load_yaml_config<T>(
    content: &str,
    source_label: &str,
    file_label: &str,
    validate: fn(&T) -> anyhow::Result<()>,
) -> anyhow::Result<T>
where
    T: DeserializeOwned,
{
    let config: T = yaml_serde::from_str(content)
        .with_context(|| format!("解析{file_label} {} 失败", source_label))?;
    validate(&config).with_context(|| format!("{file_label} {} 语义校验失败", source_label))?;
    Ok(config)
}

/// 读取启动配置文件内容，并附带统一的打开失败上下文。
fn read_config_file(config_path: &str, file_label: &str) -> anyhow::Result<String> {
    fs::read_to_string(config_path)
        .with_context(|| format!("打开{file_label} {} 失败", config_path))
}

impl GatewayConfig {
    /// 从 YAML 字符串解析并校验网关启动配置（避免热更新已读盘后二次同步打开文件）。
    ///
    /// # Errors
    /// YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_str(content: &str, source_label: &str) -> anyhow::Result<Self> {
        load_yaml_config(content, source_label, "配置文件", Self::validate)
    }

    /// 从指定路径加载并校验网关启动配置。
    ///
    /// # Errors
    /// 配置文件读取失败、YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_path(config_path: &str) -> anyhow::Result<Self> {
        let content = read_config_file(config_path, "配置文件")?;
        Self::load_from_str(&content, config_path)
    }
}

impl ConsoleServerConfig {
    /// 从 YAML 字符串解析并校验独立管理端启动配置。
    ///
    /// # Errors
    /// YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_str(content: &str, source_label: &str) -> anyhow::Result<Self> {
        load_yaml_config(content, source_label, "管理端配置文件", Self::validate)
    }

    /// 从指定路径加载并校验独立管理端启动配置。
    ///
    /// # Errors
    /// 配置文件读取失败、YAML 解析失败或启动配置语义校验不通过时返回错误。
    pub fn load_from_path(config_path: &str) -> anyhow::Result<Self> {
        let content = read_config_file(config_path, "管理端配置文件")?;
        Self::load_from_str(&content, config_path)
    }
}
