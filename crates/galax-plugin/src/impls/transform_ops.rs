use http::HeaderMap;
use http::header::{HeaderName, HeaderValue};

use crate::gm::{CompiledSm4Cipher, Sm4Mode};
use crate::impls::parse_header_name;

pub use galax_plugin_schema::transform_ops::*;

/// 编译期预拆分的字段转换操作，彻底消除每请求重复解析路径段与 SM4 轮密钥扩展开销。
#[derive(Debug, Clone)]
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
    Sm4Encrypt {
        segments: Vec<String>,
        mode: Sm4Mode,
        cipher: CompiledSm4Cipher,
    },
    Sm4Decrypt {
        segments: Vec<String>,
        mode: Sm4Mode,
        cipher: CompiledSm4Cipher,
    },
}

/// 编译后的 HTTP Header 级 SM4 加解密规则（密钥已预编译且 `Debug` 自动脱敏）。
#[derive(Debug, Clone)]
pub struct CompiledSm4HeaderOp {
    pub name: HeaderName,
    pub encrypt: bool,
    pub mode: Sm4Mode,
    pub cipher: CompiledSm4Cipher,
}

fn to_gm_sm4_mode(mode: &Sm4CipherMode) -> Sm4Mode {
    match mode {
        Sm4CipherMode::Gcm => Sm4Mode::Gcm,
        Sm4CipherMode::Cbc => Sm4Mode::Cbc,
    }
}

fn compile_sm4_op(
    path: &str,
    mode: &Sm4CipherMode,
    key: &str,
    encrypt: bool,
) -> anyhow::Result<CompiledTransformOp> {
    let cipher = CompiledSm4Cipher::from_secret_str(key).map_err(|msg| anyhow::anyhow!(msg))?;
    let segments = parse_path_segments(path)
        .into_iter()
        .map(str::to_string)
        .collect();
    let gm_mode = to_gm_sm4_mode(mode);
    Ok(if encrypt {
        CompiledTransformOp::Sm4Encrypt {
            segments,
            mode: gm_mode,
            cipher,
        }
    } else {
        CompiledTransformOp::Sm4Decrypt {
            segments,
            mode: gm_mode,
            cipher,
        }
    })
}

/// 预编译 Header 级 SM4 加解密规则列表。
pub fn compile_sm4_header_ops(
    raw: &[Sm4HeaderTransformOp],
) -> anyhow::Result<Vec<CompiledSm4HeaderOp>> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let name = parse_header_name(&item.name, "SM4 Header 名称")?;
        let encrypt = match item.action.trim().to_ascii_lowercase().as_str() {
            "encrypt" => true,
            "decrypt" => false,
            other => {
                anyhow::bail!("SM4 Header 操作 action [{other}] 非法，仅支持 encrypt 或 decrypt")
            }
        };
        let cipher = CompiledSm4Cipher::from_secret_str(item.key.expose_secret())
            .map_err(|msg| anyhow::anyhow!(msg))?;
        out.push(CompiledSm4HeaderOp {
            name,
            encrypt,
            mode: to_gm_sm4_mode(&item.mode),
            cipher,
        });
    }
    Ok(out)
}

/// 计算 Header 级国密 SM4 加解密后的新键值列表（Fail-Closed：任一 Header 失败即返回 `Err`）。
///
/// # Errors
/// SM4 加密/解密失败、解密结果非合法 UTF-8 或生成非法 HTTP Header 值时返回中文错误。
pub fn compute_sm4_header_updates(
    headers: &HeaderMap,
    ops: &[CompiledSm4HeaderOp],
) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let mut updates = Vec::with_capacity(ops.len());
    for op in ops {
        let Some(raw_val) = headers.get(&op.name) else {
            continue;
        };
        let raw_str = raw_val
            .to_str()
            .map_err(|_| format!("SM4 Header [{}] 包含非 ASCII 可见字节", op.name.as_str()))?;
        let new_val = if op.encrypt {
            op.cipher
                .encrypt_field(op.mode, raw_str.as_bytes())
                .map_err(|err| format!("SM4 Header [{}] 加密失败: {err}", op.name.as_str()))?
        } else {
            let plain = op
                .cipher
                .decrypt_field(op.mode, raw_str)
                .map_err(|err| format!("SM4 Header [{}] 解密失败: {err}", op.name.as_str()))?;
            String::from_utf8(plain)
                .map_err(|_| format!("SM4 Header [{}] 解密结果非合法 UTF-8", op.name.as_str()))?
        };
        let hv = HeaderValue::from_str(&new_val).map_err(|_| {
            format!(
                "SM4 Header [{}] 生成的值包含非法 HTTP 字符",
                op.name.as_str()
            )
        })?;
        updates.push((op.name.clone(), hv));
    }
    Ok(updates)
}

/// 在插件加载期预编译并校验全部转换操作。
pub fn try_compile_transforms(
    operations: &[TransformOp],
) -> anyhow::Result<Vec<CompiledTransformOp>> {
    let mut out = Vec::with_capacity(operations.len());
    for op in operations {
        match op {
            TransformOp::Set { path, value } => out.push(CompiledTransformOp::Set {
                segments: parse_path_segments(path)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                value: value.clone(),
            }),
            TransformOp::Remove { path } => out.push(CompiledTransformOp::Remove {
                segments: parse_path_segments(path)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            }),
            TransformOp::Rename { from, to } => out.push(CompiledTransformOp::Rename {
                from_segments: parse_path_segments(from)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                to_segments: parse_path_segments(to)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            }),
            TransformOp::Sm4Encrypt { path, mode, key } => {
                out.push(compile_sm4_op(path, mode, key.expose_secret(), true)?);
            }
            TransformOp::Sm4Decrypt { path, mode, key } => {
                out.push(compile_sm4_op(path, mode, key.expose_secret(), false)?);
            }
        }
    }
    Ok(out)
}

/// 在插件加载期预编译全部转换操作（仅限单元测试复用，生产路径必须调用 [`try_compile_transforms`]）。
#[cfg(test)]
pub fn compile_transforms(operations: &[TransformOp]) -> Vec<CompiledTransformOp> {
    try_compile_transforms(operations).unwrap_or_default()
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

/// 批量按顺序执行预编译转换操作；SM4 加解密失败时返回 `Err` 供调用方 Fail-Closed 处理。
pub fn try_apply_compiled_transforms(
    root: &mut serde_json::Value,
    operations: &[CompiledTransformOp],
) -> Result<(), String> {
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
            CompiledTransformOp::Sm4Encrypt {
                segments,
                mode,
                cipher,
            } => {
                if let Some(serde_json::Value::String(plain)) = get_json_path_mut(root, segments) {
                    *plain = cipher.encrypt_field(*mode, plain.as_bytes())?;
                }
            }
            CompiledTransformOp::Sm4Decrypt {
                segments,
                mode,
                cipher,
            } => {
                if let Some(serde_json::Value::String(encoded)) = get_json_path_mut(root, segments)
                {
                    let plain = cipher.decrypt_field(*mode, encoded)?;
                    *encoded = String::from_utf8(plain)
                        .map_err(|_| "SM4 字段解密结果非合法 UTF-8".to_string())?;
                }
            }
        }
    }
    Ok(())
}

/// 批量按顺序执行预编译转换操作（兼容既有单元测试）。
#[cfg(test)]
pub fn apply_compiled_transforms(root: &mut serde_json::Value, operations: &[CompiledTransformOp]) {
    let _ = try_apply_compiled_transforms(root, operations);
}

fn get_json_path_mut<'a, S: AsRef<str>>(
    root: &'a mut serde_json::Value,
    segments: &[S],
) -> Option<&'a mut serde_json::Value> {
    let mut current = root;
    for seg in segments {
        current = current.as_object_mut()?.get_mut(seg.as_ref())?;
    }
    Some(current)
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
        TransformOp::Sm4Encrypt { path, mode, key } => {
            let segments = parse_path_segments(path);
            if let Ok(cipher) = CompiledSm4Cipher::from_secret_str(key.expose_secret())
                && let Some(serde_json::Value::String(plain)) = get_json_path_mut(root, &segments)
                && let Ok(ct) = cipher.encrypt_field(to_gm_sm4_mode(mode), plain.as_bytes())
            {
                *plain = ct;
            }
        }
        TransformOp::Sm4Decrypt { path, mode, key } => {
            let segments = parse_path_segments(path);
            if let Ok(cipher) = CompiledSm4Cipher::from_secret_str(key.expose_secret())
                && let Some(serde_json::Value::String(encoded)) = get_json_path_mut(root, &segments)
                && let Ok(plain) = cipher.decrypt_field(to_gm_sm4_mode(mode), encoded)
                && let Ok(s) = String::from_utf8(plain)
            {
                *encoded = s;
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
