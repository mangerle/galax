//! 请求体解压插件配置类型、展示元数据与纯配置校验模块。

use crate::{PluginMeta, PluginSchema, parse_plugin_config};
use serde::Deserialize;

fn default_decompress_algorithms() -> Vec<DecompressAlgo> {
    vec![
        DecompressAlgo::Gzip,
        DecompressAlgo::Brotli,
        DecompressAlgo::Zstd,
    ]
}

fn default_10mb() -> usize {
    10 * 1024 * 1024 // 默认 10MB
}

fn default_100() -> usize {
    100 // 默认 100 倍
}

/// 支持的解压算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum DecompressAlgo {
    Gzip,
    Brotli,
    Zstd,
}

impl DecompressAlgo {
    /// 将 `Content-Encoding` 头值解析为受支持的解压算法。
    pub fn from_encoding_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_lowercase();
        match lower.as_str() {
            "gzip" => Some(Self::Gzip),
            "br" => Some(Self::Brotli),
            "zstd" => Some(Self::Zstd),
            _ => None,
        }
    }
}

/// 请求体解压插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct RequestDecompressionConfig {
    /// 允许解压的 Content-Encoding 算法，默认 ["Gzip", "Brotli", "Zstd"]
    #[serde(default = "default_decompress_algorithms")]
    pub algorithms: Vec<DecompressAlgo>,
    /// 解压后最大请求体大小（字节），防止 Zip Bomb 拒绝服务攻击，默认 10MB
    #[serde(default = "default_10mb")]
    pub max_decompressed_size: usize,
    /// 最大解压膨胀倍数（解压后体积 / 压缩前体积），超过直接拒绝，默认 100
    #[serde(default = "default_100")]
    pub max_decompression_ratio: usize,
}

/// 校验 RequestDecompression 配置字段合法性（无副作用）。
///
/// # Errors
/// 算法列表为空，或解压后大小上限/膨胀倍数上限为 0 时返回中文错误。
pub fn validate_config_fields(config: &RequestDecompressionConfig) -> anyhow::Result<()> {
    if config.algorithms.is_empty() {
        anyhow::bail!("algorithms 不能为空");
    }
    if config.max_decompressed_size == 0 {
        anyhow::bail!("max_decompressed_size 必须大于 0");
    }
    if config.max_decompression_ratio == 0 {
        anyhow::bail!("max_decompression_ratio 必须大于 0");
    }
    Ok(())
}

/// 请求体解压插件静态展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "RequestDecompression",
    title: "请求体解压 (RequestDecompression)",
    description: "自动解压客户端压缩上传的 Gzip/Brotli/Zstd 请求体，内嵌解压大小与膨胀比例校验以防御 Zip Bomb 拒绝服务攻击。",
    category: "traffic",
};

/// 从原始 JSON 参数执行纯配置校验。
///
/// # Errors
/// 配置反序列化失败或字段业务校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: RequestDecompressionConfig = parse_plugin_config(META.name, args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    PluginSchema { meta: META, validate: validate_config_args }
}
