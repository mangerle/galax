use serde::{Deserialize, Serialize};

/// 字段级转换操作定义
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

/// 解析路径为键片段列表（支持 `$.a.b`、`a.b.c`、`/a/b` 形式）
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

/// 编译期预拆分的字段转换操作，彻底消除每请求重复解析路径段产生的 `Vec` 堆分配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledTransformOp {
    Set {
        segments: Vec<String>,
        value: serde_json::Value,
    },
    Remove {
        segments: Vec<String>,
    },
    Rename {
        from_segments: Vec<String>,
        to_segments: Vec<String>,
    },
}

/// 在插件加载期预编译全部转换操作。
pub fn compile_transforms(operations: &[TransformOp]) -> Vec<CompiledTransformOp> {
    operations
        .iter()
        .map(|op| match op {
            TransformOp::Set { path, value } => CompiledTransformOp::Set {
                segments: parse_path_segments(path)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                value: value.clone(),
            },
            TransformOp::Remove { path } => CompiledTransformOp::Remove {
                segments: parse_path_segments(path)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            TransformOp::Rename { from, to } => CompiledTransformOp::Rename {
                from_segments: parse_path_segments(from)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                to_segments: parse_path_segments(to)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
        })
        .collect()
}

/// 在 JSON 对象树中设置路径对应的值（自动创建缺失的中间 Object）
pub fn set_json_path<S: AsRef<str>>(
    root: &mut serde_json::Value,
    segments: &[S],
    value: serde_json::Value,
) {
    if segments.is_empty() {
        *root = value;
        return;
    }

    let mut current = root;
    for (i, seg) in segments.iter().enumerate() {
        let seg = seg.as_ref();
        let is_last = i == segments.len() - 1;

        if !current.is_object() {
            *current = serde_json::Value::Object(serde_json::Map::new());
        }

        if is_last {
            if let Some(obj) = current.as_object_mut() {
                if let Some(slot) = obj.get_mut(seg) {
                    *slot = value;
                } else {
                    obj.insert(seg.to_string(), value);
                }
            }
            return;
        }

        // 确保下一层是 Object，已存在合法 Object 时零键名分配直接进入下一层
        let Some(obj) = current.as_object_mut() else {
            return;
        };
        if !obj.contains_key(seg) {
            obj.insert(
                seg.to_string(),
                serde_json::Value::Object(serde_json::Map::new()),
            );
        }
        let Some(next) = obj.get_mut(seg) else {
            return;
        };
        if !next.is_object() {
            *next = serde_json::Value::Object(serde_json::Map::new());
        }
        current = next;
    }
}

/// 在 JSON 对象树中删除路径对应的字段
pub fn remove_json_path<S: AsRef<str>>(
    root: &mut serde_json::Value,
    segments: &[S],
) -> Option<serde_json::Value> {
    if segments.is_empty() {
        return None;
    }

    let mut current = root;
    for (i, seg) in segments.iter().enumerate() {
        let seg = seg.as_ref();
        let is_last = i == segments.len() - 1;

        let obj = current.as_object_mut()?;

        if is_last {
            return obj.remove(seg);
        }

        let next = obj.get_mut(seg)?;
        current = next;
    }

    None
}

/// 批量按顺序执行预编译转换操作（热路径零路径解析分配）。
pub fn apply_compiled_transforms(root: &mut serde_json::Value, operations: &[CompiledTransformOp]) {
    for op in operations {
        match op {
            CompiledTransformOp::Set { segments, value } => {
                set_json_path(root, segments, value.clone());
            }
            CompiledTransformOp::Remove { segments } => {
                let _ = remove_json_path(root, segments);
            }
            CompiledTransformOp::Rename {
                from_segments,
                to_segments,
            } => {
                if let Some(val) = remove_json_path(root, from_segments) {
                    set_json_path(root, to_segments, val);
                }
            }
        }
    }
}

/// 执行单次未预编译转换操作（仅限单元测试复用）。
#[cfg(test)]
pub fn apply_transform_op(root: &mut serde_json::Value, op: &TransformOp) {
    match op {
        TransformOp::Set { path, value } => {
            let segments = parse_path_segments(path);
            set_json_path(root, &segments, value.clone());
        }
        TransformOp::Remove { path } => {
            let segments = parse_path_segments(path);
            let _ = remove_json_path(root, &segments);
        }
        TransformOp::Rename { from, to } => {
            let from_segments = parse_path_segments(from);
            let to_segments = parse_path_segments(to);
            if let Some(val) = remove_json_path(root, &from_segments) {
                set_json_path(root, &to_segments, val);
            }
        }
    }
}

/// 批量按顺序执行未预编译转换操作（仅限单元测试复用）。
#[cfg(test)]
pub fn apply_all_transforms(root: &mut serde_json::Value, operations: &[TransformOp]) {
    for op in operations {
        apply_transform_op(root, op);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_set_and_nested_creation() {
        let mut json = serde_json::json!({ "name": "galax" });
        let segments = parse_path_segments("$.metadata.gateway.version");
        set_json_path(&mut json, &segments, serde_json::json!("1.0.0"));

        assert_eq!(
            json["metadata"]["gateway"]["version"],
            serde_json::json!("1.0.0")
        );
        assert_eq!(json["name"], serde_json::json!("galax"));
    }

    #[test]
    fn test_remove_field() {
        let mut json = serde_json::json!({
            "data": {
                "secret": "123456",
                "public_id": 42
            }
        });
        let segments = parse_path_segments("data.secret");
        let removed = remove_json_path(&mut json, &segments);

        assert_eq!(removed, Some(serde_json::json!("123456")));
        assert!(json["data"].get("secret").is_none());
        assert_eq!(json["data"]["public_id"], serde_json::json!(42));
    }

    #[test]
    fn test_rename_field() {
        let mut json = serde_json::json!({
            "userName": "alice",
            "age": 20
        });
        let op = TransformOp::Rename {
            from: "userName".to_string(),
            to: "user.name".to_string(),
        };
        apply_transform_op(&mut json, &op);

        assert!(json.get("userName").is_none());
        assert_eq!(json["user"]["name"], serde_json::json!("alice"));
        assert_eq!(json["age"], serde_json::json!(20));
    }
}
