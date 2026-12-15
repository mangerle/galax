//! 动态配置统一编解码、校验与内容指纹辅助。
//!
//! # 设计原理（Why）
//! 文件、MySQL、Nacos 与 etcd 后端共享同一套 YAML/JSON 解析、发现源 ID 规范化、
//! 语义校验与序列化实现，避免各后端在错误文案、校验顺序或阻塞线程池卸载策略上漂移。

use galax_model::DynamicConfig;

use super::{ConfigStoreResult, StoreError, validate_dynamic_config};

/// 从 YAML 文本解析并校验动态配置。
///
/// 发现源缺失 ID 时先生成稳定兜底 ID，与启动配置 discovery 段保持同一契约。
pub fn parse_yaml_config(content: &str) -> anyhow::Result<DynamicConfig> {
    let mut config: DynamicConfig = yaml_serde::from_str(content)
        .map_err(|error| anyhow::anyhow!("解析动态配置内容失败: {error}"))?;
    for source in &mut config.discovery_sources {
        source.ensure_id();
    }
    config.validate()?;
    Ok(config)
}

/// 对配置文本计算轻量确定性指纹 `(字节长度, FNV-1a 64-bit)`。
///
/// 本地写回与外部监听通过该指纹去重，避免在内存中常驻整份多 MB 配置文本。
pub(crate) fn content_fingerprint(content: &str) -> (usize, u64) {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in content.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (content.len(), hash)
}

/// 为后端错误补充操作上下文；校验/冲突/不存在等业务错误保留原变体。
fn decorate_backend_error(operation: &str, error: StoreError) -> StoreError {
    match error {
        StoreError::Backend(detail) => StoreError::Backend(format!("{operation}失败: {detail}")),
        other => other,
    }
}

/// 在阻塞线程池解析 YAML 动态配置并校验。
///
/// `operation` 描述调用现场（如“加载动态配置单文件 ...”），用于构造中文错误上下文。
pub async fn parse_yaml_config_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let operation = operation.to_string();
    let join_operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        parse_yaml_config(&content).map_err(|error| {
            decorate_backend_error(&operation, StoreError::from_anyhow(&operation, error))
        })
    })
    .await
    .map_err(|error| StoreError::Backend(format!("{join_operation}任务异常退出: {error}")))?
}

/// 从 JSON 快照文本解码动态配置并执行发现源 ID 规范化与全量语义校验。
pub fn decode_json_snapshot(content: &str) -> ConfigStoreResult<DynamicConfig> {
    let mut config: DynamicConfig = serde_json::from_str(content)
        .map_err(|error| StoreError::Backend(format!("反序列化配置快照 JSON 失败: {error}")))?;
    validate_dynamic_config(&mut config)?;
    Ok(config)
}

/// 在阻塞线程池解码 JSON 动态配置快照。
pub async fn decode_json_snapshot_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let operation = operation.to_string();
    let join_operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        decode_json_snapshot(&content).map_err(|error| decorate_backend_error(&operation, error))
    })
    .await
    .map_err(|error| StoreError::Backend(format!("{join_operation}任务异常退出: {error}")))?
}

/// 将动态配置序列化为 YAML 文本。
pub fn serialize_yaml_config(config: &DynamicConfig, operation: &str) -> ConfigStoreResult<String> {
    yaml_serde::to_string(config)
        .map_err(|error| StoreError::Backend(format!("{operation}失败: {error}")))
}

/// 将动态配置序列化为 JSON 文本。
pub fn serialize_json_config(config: &DynamicConfig, operation: &str) -> ConfigStoreResult<String> {
    serde_json::to_string(config)
        .map_err(|error| StoreError::Backend(format!("{operation}失败: {error}")))
}

/// 在阻塞线程池执行语义校验并序列化为 YAML。
pub async fn validate_and_serialize_yaml_blocking(
    mut config: DynamicConfig,
    operation: &str,
) -> ConfigStoreResult<(DynamicConfig, String)> {
    let operation = operation.to_string();
    let join_operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        validate_dynamic_config(&mut config)
            .map_err(|error| decorate_backend_error(&operation, error))?;
        let content = serialize_yaml_config(&config, &format!("{operation}序列化配置为 YAML"))?;
        Ok((config, content))
    })
    .await
    .map_err(|error| StoreError::Backend(format!("{join_operation}任务异常退出: {error}")))?
}

/// 在阻塞线程池执行语义校验并序列化为 JSON。
pub async fn validate_and_serialize_json_blocking(
    mut config: DynamicConfig,
    operation: &str,
) -> ConfigStoreResult<(DynamicConfig, String)> {
    let operation = operation.to_string();
    let join_operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        validate_dynamic_config(&mut config)
            .map_err(|error| decorate_backend_error(&operation, error))?;
        let content = serialize_json_config(&config, &format!("{operation}序列化配置为 JSON"))?;
        Ok((config, content))
    })
    .await
    .map_err(|error| StoreError::Backend(format!("{join_operation}任务异常退出: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::RouteDefinition;

    #[test]
    fn yaml_roundtrip_preserves_config() {
        let mut config = DynamicConfig::default();
        config
            .routes
            .push(RouteDefinition::new("roundtrip", "lb://svc"));
        let content = serialize_yaml_config(&config, "测试序列化配置").expect("序列化应成功");
        let restored = parse_yaml_config(&content).expect("解析应成功");
        assert_eq!(format!("{restored:?}"), format!("{config:?}"));
    }

    #[test]
    fn json_roundtrip_preserves_config() {
        let mut config = DynamicConfig::default();
        config
            .routes
            .push(RouteDefinition::new("json-roundtrip", "lb://svc"));
        let content = serialize_json_config(&config, "测试序列化配置").expect("序列化应成功");
        let restored = decode_json_snapshot(&content).expect("解码应成功");
        assert_eq!(format!("{restored:?}"), format!("{config:?}"));
    }
}
