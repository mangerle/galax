//! Compression 插件配置类型、展示元数据与纯配置校验模块。

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// Compression 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "Compression",
    title: "响应动态压缩 (Compression)",
    description: "根据客户端 Accept-Encoding 请求头，对上游文本响应体动态执行 Gzip/Brotli/Zstd 压缩，节省网络带宽。",
    category: "traffic",
};

/// 默认压缩算法优先级列表。
pub fn default_algorithms() -> Vec<CompressionAlgo> {
    vec![
        CompressionAlgo::Brotli,
        CompressionAlgo::Zstd,
        CompressionAlgo::Gzip,
    ]
}

/// 默认最小压缩阈值（1KB）。
pub fn default_1024() -> usize {
    1024 // 默认 1KB
}

/// 默认压缩级别。
pub fn default_4() -> u32 {
    4
}

/// 默认可压缩的 Content-Type 前缀列表。
pub fn default_compressible_types() -> Vec<String> {
    vec![
        "text/".to_string(),
        "application/json".to_string(),
        "application/xml".to_string(),
        "application/javascript".to_string(),
        "application/wasm".to_string(),
        "image/svg+xml".to_string(),
    ]
}

/// 支持的压缩算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CompressionAlgo {
    Gzip,
    Brotli,
    Zstd,
}

impl CompressionAlgo {
    /// 返回该算法对应的 HTTP `Content-Encoding` 编码名。
    pub fn encoding_name(&self) -> &'static str {
        match self {
            CompressionAlgo::Gzip => "gzip",
            CompressionAlgo::Brotli => "br",
            CompressionAlgo::Zstd => "zstd",
        }
    }
}

/// 响应压缩插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct CompressionConfig {
    /// 启用的压缩算法及优先级（从高到低），默认 ["Brotli", "Zstd", "Gzip"]
    #[serde(default = "default_algorithms")]
    pub algorithms: Vec<CompressionAlgo>,
    /// 最小压缩阈值（字节），响应体小于此值不压缩，默认 1024
    #[serde(default = "default_1024")]
    pub min_length: usize,
    /// 可压缩的 Content-Type 前缀列表
    #[serde(default = "default_compressible_types")]
    pub content_types: Vec<String>,
    /// 压缩级别（1-9 或算法特定），默认 4
    #[serde(default = "default_4")]
    pub level: u32,
}

/// 校验响应压缩插件配置语义合法性。
///
/// # Errors
/// 启用的压缩算法列表为空时返回中文错误。
pub fn validate_compression_config(config: &CompressionConfig) -> anyhow::Result<()> {
    if config.algorithms.is_empty() {
        anyhow::bail!("algorithms 列表不能为空");
    }
    if !(1..=6).contains(&config.level) {
        anyhow::bail!(
            "Compression level 必须在 1..=6 范围内, 当前: {}",
            config.level
        );
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 Compression 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: CompressionConfig = parse_plugin_config(args)?;
    validate_compression_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
