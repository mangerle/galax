use galax_model::DynamicConfig;

use crate::store::contracts::{ConfigStoreResult, StoreError, map_validation_error};

/// 从 YAML 文本解析并校验动态配置。
///
/// # 设计原理（Why）
/// 动态配置解析统一收敛于此函数，供本地文件、Nacos/etcd 变更监听、启动迁移与控制台
/// 共用同一套反序列化、发现源 ID 兜底与语义校验规则；阻塞线程池卸载变体
/// [`crate::store::parse_dynamic_config_blocking`] 也复用本实现，避免同步与异步路径出现
/// 校验顺序或错误文案漂移。错误契约与 JSON 快照解码保持一致：语法非法返回
/// [`StoreError::Backend`]，语义校验失败返回 [`StoreError::Validation`]。
/// # 代价与局限
/// 解析阶段返回领域错误，调用方若需要保留 HTTP 状态映射可直接匹配 `StoreError` 变体。
/// # Errors
/// YAML 语法非法返回 [`StoreError::Backend`]；配置未通过全量语义校验返回
/// [`StoreError::Validation`]。
pub fn parse_dynamic_config(content: &str) -> ConfigStoreResult<DynamicConfig> {
    let config = deserialize_dynamic_config(content)?;
    config.validate().map_err(map_validation_error)?;
    Ok(config)
}

/// 仅执行 YAML 反序列化与发现源 ID 规范化，不执行全量语义校验。
///
/// # 设计原理（Why）
/// 写路径在 `modify_all` 内读取旧配置时若先做一次全量语义校验，修改完成后还会再次
/// 校验，较大配置会产生双倍校验开销。本函数仅供写路径读取阶段复用，读取后必须由
/// `validate_dynamic_config` 在持久化前完成唯一一次完整语义校验；对外读取与热更新
/// 仍必须使用 [`parse_dynamic_config`] 保证非法配置不会进入运行态。
/// # Errors
/// YAML 语法非法时返回 [`StoreError::Backend`]。
pub(crate) fn deserialize_dynamic_config(content: &str) -> ConfigStoreResult<DynamicConfig> {
    let mut config: DynamicConfig = yaml_serde::from_str(content)
        .map_err(|error| StoreError::Backend(format!("解析动态配置内容失败: {error}")))?;
    normalize_dynamic_config_ids(&mut config);
    Ok(config)
}

/// 为缺失 id 的发现源生成稳定兜底标识。
///
/// 供 YAML/JSON 解码与持久化边界校验统一复用，保证发现源在下游增删与 diff 前已具备定位键。
pub(crate) fn normalize_dynamic_config_ids(config: &mut DynamicConfig) {
    for source in &mut config.discovery_sources {
        source.ensure_id();
    }
}
