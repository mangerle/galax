//! 动态配置统一编解码、校验与内容指纹辅助。
//!
//! # 设计原理（Why）
//! 文件、MySQL、Nacos 与 etcd 后端共享同一套 YAML/JSON 解析、发现源 ID 规范化、
//! 语义校验与序列化实现，避免各后端在错误文案、校验顺序或阻塞线程池卸载策略上漂移。

use galax_model::DynamicConfig;

use crate::dynamic::{deserialize_dynamic_config, parse_dynamic_config};

use super::{ConfigStoreResult, StoreError, validate_dynamic_config};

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

/// 在阻塞线程池执行配置编解码任务，并统一转换阻塞任务 join 失败错误。
async fn run_blocking<T>(
    operation: &str,
    task: impl FnOnce() -> ConfigStoreResult<T> + Send + 'static,
) -> ConfigStoreResult<T>
where
    T: Send + 'static,
{
    let join_operation = operation.to_string();
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| StoreError::Backend(format!("{join_operation}任务异常退出: {error}")))?
}

/// 在阻塞线程池解析并校验 YAML 动态配置。
///
/// `operation` 描述调用现场（如“从 Nacos 加载配置(...)”），统一作为错误上下文
/// 前缀注入一次，避免与内部错误信息重复拼接。
///
/// # Errors
/// YAML 语法错误返回携带操作上下文的 [`StoreError::Backend`]；语义校验失败保留
/// [`StoreError::Validation`]；阻塞任务异常退出返回任务退出错误。
pub async fn parse_dynamic_config_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        parse_dynamic_config(&content)
            .map_err(|error| decorate_backend_error(&task_operation, error))
    })
    .await
}

/// 在阻塞线程池仅反序列化 YAML 动态配置（不做全量语义校验）。
///
/// 仅用于写路径 `modify_all` 读取旧配置阶段，持久化前必须再执行一次
/// [`validate_and_serialize_yaml_blocking`]；对外读取仍应使用
/// [`parse_dynamic_config_blocking`]。
pub(crate) async fn deserialize_dynamic_config_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        deserialize_dynamic_config(&content)
            .map_err(|error| decorate_backend_error(&task_operation, error))
    })
    .await
}

/// 仅反序列化 JSON 配置快照并规范化发现源 ID，不执行全量语义校验。
///
/// 仅用于写路径读取旧配置阶段复用，调用方随后必须在写入前执行完整校验。
pub(crate) fn deserialize_json_snapshot(content: &str) -> ConfigStoreResult<DynamicConfig> {
    let mut config: DynamicConfig = serde_json::from_str(content)
        .map_err(|error| StoreError::Backend(format!("反序列化配置快照 JSON 失败: {error}")))?;
    crate::dynamic::normalize_dynamic_config_ids(&mut config);
    Ok(config)
}

/// 从 JSON 快照文本解码动态配置并执行发现源 ID 规范化与全量语义校验。
pub fn decode_json_snapshot(content: &str) -> ConfigStoreResult<DynamicConfig> {
    let mut config = deserialize_json_snapshot(content)?;
    validate_dynamic_config(&mut config)?;
    Ok(config)
}

/// 在阻塞线程池仅反序列化 JSON 动态配置快照（不做全量语义校验）。
///
/// 仅用于写路径 `modify_all` 读取旧配置阶段，写入前必须执行完整校验。
pub(crate) async fn deserialize_json_snapshot_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        deserialize_json_snapshot(&content)
            .map_err(|error| decorate_backend_error(&task_operation, error))
    })
    .await
}

/// 在阻塞线程池解码 JSON 动态配置快照并执行全量语义校验。
pub async fn decode_json_snapshot_blocking(
    content: String,
    operation: &str,
) -> ConfigStoreResult<DynamicConfig> {
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        decode_json_snapshot(&content)
            .map_err(|error| decorate_backend_error(&task_operation, error))
    })
    .await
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
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        validate_dynamic_config(&mut config)
            .map_err(|error| decorate_backend_error(&task_operation, error))?;
        let content =
            serialize_yaml_config(&config, &format!("{task_operation}序列化配置为 YAML"))?;
        Ok((config, content))
    })
    .await
}

/// 在阻塞线程池执行语义校验并序列化为 JSON。
pub async fn validate_and_serialize_json_blocking(
    mut config: DynamicConfig,
    operation: &str,
) -> ConfigStoreResult<(DynamicConfig, String)> {
    let task_operation = operation.to_string();
    run_blocking(operation, move || {
        validate_dynamic_config(&mut config)
            .map_err(|error| decorate_backend_error(&task_operation, error))?;
        let content =
            serialize_json_config(&config, &format!("{task_operation}序列化配置为 JSON"))?;
        Ok((config, content))
    })
    .await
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
        let restored = parse_dynamic_config(&content).expect("解析应成功");
        assert_eq!(format!("{restored:?}"), format!("{config:?}"));
    }

    #[tokio::test]
    async fn blocking_parse_error_contains_operation_context_once() {
        let error = parse_dynamic_config_blocking(
            "routes: \"not-a-list\"\n".to_string(),
            "测试加载动态配置",
        )
        .await
        .expect_err("非法 YAML 应解析失败");
        let message = error.to_string();
        assert!(
            message.contains("解析动态配置内容失败"),
            "应保留底层解析错误: {message}"
        );
        assert_eq!(
            message.matches("测试加载动态配置").count(),
            1,
            "操作上下文不得重复拼接: {message}"
        );
    }

    #[tokio::test]
    async fn blocking_yaml_validation_error_preserves_validation_variant() {
        let error = parse_dynamic_config_blocking(
            "routes:\n  - id: bad\n    uri: \"\"\n".to_string(),
            "测试解析非法语义 YAML",
        )
        .await
        .expect_err("语义校验失败应返回错误");
        assert!(matches!(error, StoreError::Validation(_)));
    }

    #[tokio::test]
    async fn yaml_and_json_syntax_errors_return_backend_variant() {
        let yaml_error =
            parse_dynamic_config_blocking("routes: [unclosed".to_string(), "测试解析 YAML")
                .await
                .expect_err("非法 YAML 语法应解析失败");
        assert!(matches!(yaml_error, StoreError::Backend(_)));

        let json_error = decode_json_snapshot_blocking("{not-json".to_string(), "测试解析 JSON")
            .await
            .expect_err("非法 JSON 语法应解析失败");
        assert!(matches!(json_error, StoreError::Backend(_)));
    }

    #[test]
    fn raw_yaml_deserialize_skips_semantic_validation_until_write_boundary() {
        let content = "routes:\n  - id: bad\n    uri: \"\"\n";
        assert!(
            matches!(
                parse_dynamic_config(content),
                Err(StoreError::Validation(_))
            ),
            "对外 YAML 解析入口必须执行语义校验并返回 Validation"
        );
        let raw = deserialize_dynamic_config(content).expect("原始反序列化应只做语法解析");
        assert_eq!(raw.routes.len(), 1);
        let mut config = raw;
        assert!(
            matches!(
                validate_dynamic_config(&mut config),
                Err(StoreError::Validation(_))
            ),
            "写入前校验边界仍必须拒绝非法配置"
        );
    }

    #[test]
    fn raw_json_deserialize_skips_semantic_validation_until_write_boundary() {
        let mut invalid = DynamicConfig::default();
        invalid.routes.push(RouteDefinition::new("bad", ""));
        let json = serialize_json_config(&invalid, "测试序列化配置").expect("序列化应成功");
        assert!(
            decode_json_snapshot(&json).is_err(),
            "对外解码入口必须执行语义校验"
        );
        let mut raw = deserialize_json_snapshot(&json).expect("原始 JSON 解码应只做语法解析");
        assert_eq!(raw.routes.len(), 1);
        assert!(matches!(
            validate_dynamic_config(&mut raw),
            Err(StoreError::Validation(_))
        ));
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

#[cfg(test)]
mod embedded_plugin_validation_tests {
    use crate::parse_dynamic_config;

    #[test]
    fn embedded_invalid_plugin_configs_are_rejected_at_persist_boundary() {
        let cases = [
            r#"
routes:
  - id: r1
    uri: "lb://svc"
    predicates:
      path: ["/**"]
    plugins:
      - name: Jwt
        args: {}
"#,
            r#"
global_plugins:
  - name: Cors
    args: null
"#,
            r#"
mcp:
  plugins:
    - name: RequestValidator
      args:
        schema:
          type: object
        max_body_size: 0
"#,
        ];
        for yaml in cases {
            let err = parse_dynamic_config(yaml)
                .expect_err("路由/全局/MCP 内嵌非法插件配置必须在持久化边界被拒绝");
            assert!(
                format!("{err:?}").contains("插件配置"),
                "错误应指明插件配置无效，实际: {err:?}"
            );
        }
    }
}
