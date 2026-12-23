//! 共享 JSON 字段转换配置操作定义与纯路径解析辅助。

use galax_model::SecretString;
use serde::{Deserialize, Serialize};

/// 国密 SM4 加密模式配置。
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Sm4CipherMode {
    #[default]
    Gcm,
    Cbc,
}

/// 请求/响应头级 SM4 加解密规则配置（密钥以 [`SecretString`] 封装，防止 `Debug` 泄漏）。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Sm4HeaderTransformOp {
    /// 目标 HTTP Header 名称。
    pub name: String,
    /// `encrypt` 或 `decrypt`。
    pub action: String,
    /// 加密模式：`gcm`（默认）或 `cbc`。
    #[serde(default)]
    pub mode: Sm4CipherMode,
    /// 16 字节 SM4 密钥（32 位 hex 或 Base64 编码）。
    pub key: SecretString,
}

/// 字段级转换操作定义。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "action")]
pub enum TransformOp {
    /// 追加/覆盖字段（支持点分路径定位），值为固定 JSON 值
    #[serde(rename = "set")]
    Set {
        path: String,
        value: serde_json::Value,
    },
    /// 删除字段
    #[serde(rename = "remove")]
    Remove { path: String },
    /// 重命名字段
    #[serde(rename = "rename")]
    Rename { from: String, to: String },
    /// 使用国密 SM4 加密指定 JSON 字符串字段（输出 Base64）。
    #[serde(rename = "sm4_encrypt")]
    Sm4Encrypt {
        path: String,
        #[serde(default)]
        mode: Sm4CipherMode,
        key: SecretString,
    },
    /// 使用国密 SM4 解密指定 JSON Base64 字符串字段。
    #[serde(rename = "sm4_decrypt")]
    Sm4Decrypt {
        path: String,
        #[serde(default)]
        mode: Sm4CipherMode,
        key: SecretString,
    },
}

/// 解析路径为键片段列表（支持 `$.a.b`、`a.b.c`、`/a/b` 形式）。
pub fn parse_path_segments(path: &str) -> Vec<&str> {
    let trimmed = path.trim();
    let normalized = trimmed.strip_prefix("$.").unwrap_or(trimmed);
    let normalized = normalized.strip_prefix('$').unwrap_or(normalized);
    let normalized = normalized.strip_prefix('/').unwrap_or(normalized);

    normalized
        .split(['.', '/'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}
