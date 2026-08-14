use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
    /// 从请求头中提取值注入到 body 字段
    #[serde(rename = "inject_header")]
    InjectHeader { header: String, path: String },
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

/// 在 JSON 对象树中设置路径对应的值（自动创建缺失的中间 Object）
pub fn set_json_path(root: &mut serde_json::Value, segments: &[&str], value: serde_json::Value) {
    if segments.is_empty() {
        *root = value;
        return;
    }

    let mut current = root;
    for (i, &seg) in segments.iter().enumerate() {
        let is_last = i == segments.len() - 1;

        if !current.is_object() {
            *current = serde_json::Value::Object(serde_json::Map::new());
        }

        if is_last {
            if let Some(obj) = current.as_object_mut() {
                obj.insert(seg.to_string(), value);
            }
            return;
        }

        // 确保下一层是 Object
        let obj = current.as_object_mut().unwrap();
        if !obj.contains_key(seg) || !obj.get(seg).unwrap().is_object() {
            obj.insert(
                seg.to_string(),
                serde_json::Value::Object(serde_json::Map::new()),
            );
        }
        current = obj.get_mut(seg).unwrap();
    }
}

/// 在 JSON 对象树中删除路径对应的字段
pub fn remove_json_path(
    root: &mut serde_json::Value,
    segments: &[&str],
) -> Option<serde_json::Value> {
    if segments.is_empty() {
        return None;
    }

    let mut current = root;
    for (i, &seg) in segments.iter().enumerate() {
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

/// 执行单次转换操作
pub fn apply_transform_op(
    root: &mut serde_json::Value,
    op: &TransformOp,
    injected_headers: &HashMap<String, String>,
) {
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
        TransformOp::InjectHeader { header, path } => {
            if let Some(header_val) = injected_headers.get(header) {
                let segments = parse_path_segments(path);
                // 尝试解析为 JSON 值（如数字/布尔/JSON对象），解析失败则作为 String
                let json_val = serde_json::from_str::<serde_json::Value>(header_val)
                    .unwrap_or_else(|_| serde_json::Value::String(header_val.clone()));
                set_json_path(root, &segments, json_val);
            }
        }
    }
}

/// 批量按顺序执行所有转换操作
pub fn apply_all_transforms(
    root: &mut serde_json::Value,
    operations: &[TransformOp],
    injected_headers: &HashMap<String, String>,
) {
    for op in operations {
        apply_transform_op(root, op, injected_headers);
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
        apply_transform_op(&mut json, &op, &HashMap::new());

        assert!(json.get("userName").is_none());
        assert_eq!(json["user"]["name"], serde_json::json!("alice"));
        assert_eq!(json["age"], serde_json::json!(20));
    }

    #[test]
    fn test_inject_header() {
        let mut json = serde_json::json!({ "id": 1 });
        let mut headers = HashMap::new();
        headers.insert("X-User-Id".to_string(), "user_998".to_string());

        let op = TransformOp::InjectHeader {
            header: "X-User-Id".to_string(),
            path: "$.context.user_id".to_string(),
        };
        apply_transform_op(&mut json, &op, &headers);

        assert_eq!(json["context"]["user_id"], serde_json::json!("user_998"));
    }
}
