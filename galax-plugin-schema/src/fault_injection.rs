//! FaultInjection 插件配置结构、展示元数据与纯配置校验。

use std::str::FromStr;

use http::header::HeaderName;
use serde::Deserialize;

pub use crate::mock::DelaySpec;

/// 故障注入插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct FaultInjectionConfig {
    /// 延迟注入配置 (可选)
    pub delay: Option<DelayFaultConfig>,

    /// 错误中断配置 (可选)
    pub abort: Option<AbortFaultConfig>,

    /// 测试 Header 条件匹配规则 (可选)。
    /// 若配置，则仅在请求头满足该规则时才触发故障抽样；未配置时对所有请求生效。
    pub match_header: Option<HeaderMatchRule>,
}

/// 延迟注入配置细节。
#[derive(Debug, Clone, Deserialize)]
pub struct DelayFaultConfig {
    /// 触发概率 (0.0 ~ 100.0)，例如 10.0 表示 10% 的请求注入延迟
    pub percentage: f64,

    /// 延迟规格 (固定 ms 或 随机区间)
    #[serde(flatten)]
    pub spec: FaultDelaySpec,
}

/// 延迟规格（复用公共 `DelaySpec`）。
pub type FaultDelaySpec = DelaySpec;

/// 错误中断配置细节。
#[derive(Debug, Clone, Deserialize)]
pub struct AbortFaultConfig {
    /// 触发概率 (0.0 ~ 100.0)
    pub percentage: f64,

    /// 注入的 HTTP 状态码 (200 ~ 599)，例如 500 / 503
    pub status: u16,

    /// 自定义响应体 (可选)
    pub body: Option<String>,
}

/// Header 条件匹配规则。
#[derive(Debug, Clone, Deserialize)]
pub struct HeaderMatchRule {
    /// 请求头 Key (不区分大小写，如 "X-Chaos-Test")
    pub name: String,

    /// 期待匹配的 Value (可选；若省略，只要包含该请求头即视为匹配)
    pub value: Option<String>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "FaultInjection",
    title: "故障注入 (FaultInjection)",
    description: "为微服务容错性测试与混沌工程提供按概率注入响应延迟 (Delay) 与 HTTP 错误码短路 (Abort) 的能力。",
    category: "traffic",
};

/// 校验并解析 Header 匹配规则中的头名称，供预检与运行时构建共用。
pub fn parse_match_header_name(name: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_str(name).map_err(|error| {
        anyhow::anyhow!("match_header.name [{name}] 不是合法的 HTTP 头名: {error}")
    })
}

/// 校验 FaultInjection 配置字段合法性（无副作用）。
pub fn validate_config_fields(config: &FaultInjectionConfig) -> anyhow::Result<()> {
    if config.delay.is_none() && config.abort.is_none() {
        anyhow::bail!("FaultInjection 插件必须配置 delay 或 abort 至少一项");
    }

    if let Some(delay) = &config.delay {
        if !(0.0..=100.0).contains(&delay.percentage) {
            anyhow::bail!(
                "delay.percentage 必须落在 [0.0, 100.0] 区间内, 当前: {}",
                delay.percentage
            );
        }
        const MAX_DELAY_MS: u64 = 60_000;
        delay.spec.validate(MAX_DELAY_MS, "FaultInjection")?;
    }

    if let Some(abort) = &config.abort {
        if !(0.0..=100.0).contains(&abort.percentage) {
            anyhow::bail!(
                "abort.percentage 必须落在 [0.0, 100.0] 区间内, 当前: {}",
                abort.percentage
            );
        }
        if !(200..=599).contains(&abort.status) {
            anyhow::bail!("无效的 HTTP 状态码: {}, 必须落在 200..=599", abort.status);
        }
    }

    if let Some(rule) = &config.match_header {
        let _ = parse_match_header_name(&rule.name)?;
    }

    Ok(())
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<FaultInjectionConfig>(META.name, args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
