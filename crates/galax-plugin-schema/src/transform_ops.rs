//! 共享 JSON 字段转换配置操作定义与纯路径解析辅助。

use serde::{Deserialize, Serialize};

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
