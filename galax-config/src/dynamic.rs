use galax_model::DynamicConfig;

/// 从 YAML 文本解析并校验动态配置。
///
/// # 设计原理（Why）
/// 动态配置解析统一收敛于此函数，供本地文件、Nacos/etcd 变更监听、启动迁移与控制台
/// 共用同一套反序列化、发现源 ID 兜底与语义校验规则；阻塞线程池卸载变体
/// [`crate::store::parse_dynamic_config_blocking`] 也复用本实现，避免同步与异步路径出现
/// 校验顺序或错误文案漂移。
/// # 代价与局限
/// 解析失败与校验失败均以 `anyhow` 错误链返回，调用方需按所在层级决定包装为
/// [`crate::StoreError`] 还是直接记录日志。
/// # Errors
/// YAML 语法非法或配置未通过全量语义校验时返回携带中文上下文的错误。
pub fn parse_dynamic_config(content: &str) -> anyhow::Result<DynamicConfig> {
    let config = deserialize_dynamic_config(content)?;
    config.validate()?;
    Ok(config)
}

/// 仅执行 YAML 反序列化与发现源 ID 规范化，不执行全量语义校验。
///
/// # 设计原理（Why）
/// 写路径在 `modify_all` 内读取旧配置时若先做一次全量语义校验，修改完成后还会再次
/// 校验，较大配置会产生双倍校验开销。本函数仅供写路径读取阶段复用，读取后必须由
/// `validate_dynamic_config` 在持久化前完成唯一一次完整语义校验；对外读取与热更新
/// 仍必须使用 [`parse_dynamic_config`] 保证非法配置不会进入运行态。
pub(crate) fn deserialize_dynamic_config(content: &str) -> anyhow::Result<DynamicConfig> {
    let mut config: DynamicConfig = yaml_serde::from_str(content)
        .map_err(|error| anyhow::anyhow!("解析动态配置内容失败: {error}"))?;
    for source in &mut config.discovery_sources {
        source.ensure_id();
    }
    Ok(config)
}
