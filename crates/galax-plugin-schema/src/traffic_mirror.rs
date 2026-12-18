//! TrafficMirror 插件配置类型、展示元数据与纯配置校验模块。

use serde::Deserialize;
use url::Url;

use crate::{PluginMeta, parse_plugin_config};

/// TrafficMirror 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "TrafficMirror",
    title: "流量镜像 (TrafficMirror)",
    description: "将线上真实请求异步复制一份发送给影子测试服务，支持采样率与请求体镜像，主链路零阻塞。",
    category: "traffic",
};

/// 默认镜像采样率（全量镜像）。
pub fn default_sample_rate() -> f64 {
    1.0
}

/// 默认镜像请求体最大缓冲大小（1MB）。
pub fn default_body_limit() -> usize {
    1024 * 1024 // 默认 1MB
}

/// 默认影子请求超时时间（秒）。
pub fn default_timeout() -> u64 {
    5 // 默认 5 秒
}

/// 默认最大在途并发镜像任务数。
pub fn default_max_concurrent_mirrors() -> usize {
    1024 // 默认最大 1024 个在途并发镜像任务
}

/// 流量镜像插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficMirrorConfig {
    /// 影子服务地址（如 "http://shadow-backend:8080"）
    pub target: String,
    /// 镜像采样率（0.0 ~ 1.0），默认 1.0 全量镜像
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
    /// 是否镜像请求体（POST/PUT），默认 false（仅镜像无 body 请求）
    #[serde(default)]
    pub mirror_body: bool,
    /// 镜像请求体的最大缓冲大小（字节），默认 1MB
    #[serde(default = "default_body_limit")]
    pub body_limit: usize,
    /// 影子请求超时时间（秒），默认 5
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// 最大在途并发镜像任务数，超过时主动丢弃防止 OOM (RES-1)，默认 1024
    #[serde(default = "default_max_concurrent_mirrors")]
    pub max_concurrent_mirrors: usize,
    /// 用户自定义额外剥离的敏感头列表 (SEC-3)
    #[serde(default)]
    pub strip_headers: Vec<String>,
}

/// 影子服务目标：支持静态 HTTP(S) 地址或服务发现 `lb://` / `lbs://` 服务名。
#[derive(Debug, Clone)]
pub enum MirrorTarget {
    Direct(Url),
    LoadBalance { service: String, is_tls: bool },
}

/// 解析并校验影子服务目标地址（支持 HTTP(S) 静态地址与 `lb://` / `lbs://` 服务发现服务名）。
///
/// # Errors
/// 服务名为空、URL 格式非法或 scheme 不在 `http`/`https`/`lb`/`lbs` 范围时返回中文错误。
pub fn parse_mirror_target(raw: &str) -> anyhow::Result<MirrorTarget> {
    if let Some(service) = raw.strip_prefix("lb://") {
        let service = service.trim_end_matches('/').trim().to_string();
        if service.is_empty() {
            anyhow::bail!("影子服务地址 target [{}] 缺少服务名", raw);
        }
        return Ok(MirrorTarget::LoadBalance {
            service,
            is_tls: false,
        });
    }
    if let Some(service) = raw.strip_prefix("lbs://") {
        let service = service.trim_end_matches('/').trim().to_string();
        if service.is_empty() {
            anyhow::bail!("影子服务地址 target [{}] 缺少服务名", raw);
        }
        return Ok(MirrorTarget::LoadBalance {
            service,
            is_tls: true,
        });
    }
    let target_url = Url::parse(raw)
        .map_err(|e| anyhow::anyhow!("影子服务地址 target [{}] 无效: {:?}", raw, e))?;
    if target_url.scheme() != "http" && target_url.scheme() != "https" {
        anyhow::bail!("影子服务地址 scheme 必须为 http、https、lb 或 lbs: {}", raw);
    }
    Ok(MirrorTarget::Direct(target_url))
}

/// 校验流量镜像插件配置语义合法性。
///
/// # Errors
/// 影子服务地址非法、采样率不在 `[0.0, 1.0]` 或 `body_limit` 为 0 时返回中文错误。
pub fn validate_traffic_mirror_config(config: &TrafficMirrorConfig) -> anyhow::Result<()> {
    parse_mirror_target(&config.target)?;
    if !(0.0..=1.0).contains(&config.sample_rate) {
        anyhow::bail!(
            "镜像采样率 sample_rate 必须落在 [0.0, 1.0] 区间内, 当前: {}",
            config.sample_rate
        );
    }
    if config.body_limit == 0 {
        anyhow::bail!("body_limit 不能为 0");
    }
    if config.timeout_secs == 0 {
        anyhow::bail!("timeout_secs 不能为 0");
    }
    if config.max_concurrent_mirrors == 0 {
        anyhow::bail!("max_concurrent_mirrors 不能为 0");
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 TrafficMirror 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: TrafficMirrorConfig = parse_plugin_config(args)?;
    validate_traffic_mirror_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
