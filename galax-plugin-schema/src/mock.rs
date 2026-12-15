//! Mock 插件配置结构、展示元数据与纯配置校验。

use std::collections::HashMap;

use serde::Deserialize;

/// 通用延迟规格（`Mock` 与 `FaultInjection` 共享）。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum DelaySpec {
    /// 固定延迟毫秒数
    Fixed { ms: u64 },
    /// 随机延迟闭区间 `[min_ms, max_ms]` 均匀采样
    Random { min_ms: u64, max_ms: u64 },
}

impl DelaySpec {
    /// 校验随机延迟区间顺序与最大延迟上限（防 worker 请求槽阻塞型 DoS）。
    pub fn validate(&self, max_delay_ms: u64, plugin_label: &str) -> anyhow::Result<()> {
        let upper = match self {
            Self::Fixed { ms } => *ms,
            Self::Random { min_ms, max_ms } => {
                if max_ms < min_ms {
                    anyhow::bail!("随机延迟区间上界({max_ms})不能小于下界({min_ms})");
                }
                *max_ms
            }
        };
        if upper > max_delay_ms {
            anyhow::bail!("{plugin_label} 延迟上限为 {max_delay_ms}ms, 当前配置最大 {upper}ms");
        }
        Ok(())
    }
}

/// Mock 插件配置。
///
/// 命中路由即短路返回固定响应,不转发上游,用于联调占位、降级 mock 与容错测试。
#[derive(Deserialize)]
pub struct MockConfig {
    /// 响应状态码,省略时默认 200
    pub status: Option<u16>,

    /// 响应体,省略时为空字符串
    #[serde(default)]
    pub body: String,

    /// Content-Type 响应头,省略时默认 application/json。
    /// 若 `headers` 中显式配置了 Content-Type,则以 `headers` 为准。
    pub content_type: Option<String>,

    /// 额外自定义响应头,省略时无
    pub headers: Option<HashMap<String, String>>,

    /// 响应延迟模拟,省略时不延迟
    pub delay: Option<MockDelay>,
}

/// 响应延迟模式（复用公共 `DelaySpec`）。
pub type MockDelay = DelaySpec;

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "Mock",
    title: "Mock 固定响应 (Mock)",
    description: "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
    category: "traffic",
};

/// 校验 Mock 配置状态码与延迟区间合法性（无响应体拷贝副作用）。
pub fn validate_config_fields(config: &MockConfig) -> anyhow::Result<()> {
    let status = config.status.unwrap_or(200);
    // 1xx 是信息性响应,无 body 语义,不能作为最终响应下发(客户端会解析错乱)
    if !(200..=599).contains(&status) {
        anyhow::bail!("无效的 HTTP 状态码: {status},必须落在 200..=599");
    }

    // 延迟上限(与 FaultInjection 同口径):注入的 sleep 占用同步工作线程/请求槽,
    // 过大配置等于配置型 DoS(工作线程数量有限,每请求阻塞占一个并发槽)。
    const MAX_DELAY_MS: u64 = 60_000;
    if let Some(delay) = &config.delay {
        delay.validate(MAX_DELAY_MS, "Mock")?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<MockConfig>(META.name, args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
