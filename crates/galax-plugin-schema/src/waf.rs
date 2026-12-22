//! Waf 插件配置类型、展示元数据与纯配置校验。
//!
//! # 设计原理（Why）
//! - 配置校验集中在 schema 层，管理端预检与数据面插件构造共享同一份判据；
//! - 自定义规则在配置期完成正则合法性、数量与长度限制校验，避免热更新或请求期出现
//!   非法正则与大规则集拖垮数据面；
//! - 例外白名单按规则 ID + 目标来源 + 字段名精确收敛，不提供“整站关闭 WAF”的粗粒度开关，
//!   降低配置事故导致安全边界失守的风险。

use std::collections::HashSet;

use serde::Deserialize;

use crate::ip_pattern::{parse_ip_pattern, parse_trusted_proxies};
pub use crate::waf_builtin::{
    WAF_BUILTIN_RULES, WafBuiltinMatcher, WafBuiltinRule, WafStructuralCheck,
    builtin_known_rule_ids, builtin_rules_for_group,
};
use crate::{PluginMeta, parse_plugin_config};

/// 请求体检查默认上限（64KB）。
pub fn default_64kb() -> usize {
    64 * 1024
}

/// 默认拦截状态码 403。
pub fn default_403() -> u16 {
    403
}

/// 默认异常评分阈值：达到该分值即拦截（内置规则默认单项 10 分）。
pub fn default_anomaly_threshold() -> u32 {
    10
}

/// 自定义规则默认分值。
pub fn default_custom_score() -> u32 {
    10
}

/// 默认自动封禁窗口（秒）。
pub fn default_ban_window_secs() -> u64 {
    60
}

/// 默认自动封禁触发分数。
pub fn default_ban_trigger_score() -> u32 {
    30
}

/// 默认单次封禁时长（秒）。
pub fn default_ban_secs() -> u64 {
    300
}

/// 默认封禁状态本地缓存 TTL（秒）。
pub fn default_ban_cache_ttl_secs() -> u64 {
    5
}

/// 默认 Redis 操作超时（毫秒）。
pub fn default_ban_timeout_ms() -> u64 {
    30
}

/// 默认自动封禁 Redis 命名空间。
pub fn default_ban_namespace() -> String {
    "default".to_string()
}

/// 默认启用全部高置信度内置 WAF 规则分组。
pub fn default_all_rules() -> Vec<WafRule> {
    vec![
        WafRule::SqlInjection,
        WafRule::Xss,
        WafRule::PathTraversal,
        WafRule::CommandInjection,
        WafRule::ProtocolViolation,
        WafRule::ScannerDetection,
        WafRule::PhpInjection,
        WafRule::GenericInjection,
        WafRule::JavaInjection,
    ]
}

/// 默认自定义规则目标来源：覆盖全部请求来源。
pub fn default_all_targets() -> Vec<WafTarget> {
    vec![
        WafTarget::Path,
        WafTarget::Query,
        WafTarget::Header,
        WafTarget::Cookie,
        WafTarget::Body,
    ]
}

/// WAF 内置规则分组。
///
/// 分组用于配置默认启用范围与组级例外；具体规则 ID 见 [`WAF_BUILTIN_RULES`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum WafRule {
    SqlInjection,
    Xss,
    PathTraversal,
    CommandInjection,
    ProtocolViolation,
    ScannerDetection,
    PhpInjection,
    GenericInjection,
    JavaInjection,
}

impl WafRule {
    /// 规则分组中文展示名称（日志与错误文案使用）。
    pub fn name(&self) -> &'static str {
        match self {
            WafRule::SqlInjection => "SQL注入攻击 (SqlInjection)",
            WafRule::Xss => "跨站脚本攻击 (XSS)",
            WafRule::PathTraversal => "目录路径穿越/本地文件包含 (PathTraversal)",
            WafRule::CommandInjection => "系统命令注入 (CommandInjection)",
            WafRule::ProtocolViolation => "协议走私/违规 (ProtocolViolation)",
            WafRule::ScannerDetection => "安全扫描器识别 (ScannerDetection)",
            WafRule::PhpInjection => "PHP注入攻击 (PhpInjection)",
            WafRule::GenericInjection => "通用注入/SSRF/SSTI (GenericInjection)",
            WafRule::JavaInjection => "Java注入攻击 (JavaInjection)",
        }
    }

    /// 稳定的分组标识（用于配置开关、异常评分与组级例外白名单）。
    pub fn rule_id(&self) -> &'static str {
        match self {
            WafRule::SqlInjection => "SqlInjection",
            WafRule::Xss => "Xss",
            WafRule::PathTraversal => "PathTraversal",
            WafRule::CommandInjection => "CommandInjection",
            WafRule::ProtocolViolation => "ProtocolViolation",
            WafRule::ScannerDetection => "ScannerDetection",
            WafRule::PhpInjection => "PhpInjection",
            WafRule::GenericInjection => "GenericInjection",
            WafRule::JavaInjection => "JavaInjection",
        }
    }

    /// 分组默认风险分；具体内置规则可覆盖该分值。
    pub fn score(&self) -> u32 {
        10
    }
}

/// WAF 检测模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
pub enum WafMode {
    /// 命中评分达到阈值时拦截请求。
    #[default]
    Block,
    /// 仅记录命中与评分，不拦截请求（用于规则灰度与误报观察）。
    Detect,
}

/// WAF 检测目标来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum WafTarget {
    Path,
    Query,
    Header,
    Cookie,
    Body,
}

impl WafTarget {
    /// 目标来源中文/英文稳定标识。
    pub fn as_str(&self) -> &'static str {
        match self {
            WafTarget::Path => "path",
            WafTarget::Query => "query",
            WafTarget::Header => "header",
            WafTarget::Cookie => "cookie",
            WafTarget::Body => "body",
        }
    }
}

/// 自定义规则严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WafSeverity {
    Low,
    #[default]
    Medium,
    High,
    Critical,
}

impl WafSeverity {
    /// 日志展示字符串。
    pub fn as_str(&self) -> &'static str {
        match self {
            WafSeverity::Low => "low",
            WafSeverity::Medium => "medium",
            WafSeverity::High => "high",
            WafSeverity::Critical => "critical",
        }
    }
}

/// 自定义检测规则。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WafCustomRule {
    /// 规则唯一标识（不可与内置规则 ID 冲突）。
    pub id: String,
    /// `regex::bytes` 语法正则，编译期以 Unicode 关闭模式预编译。
    pub pattern: String,
    /// 生效的请求来源，缺省覆盖全部来源。
    #[serde(default = "default_all_targets")]
    pub targets: Vec<WafTarget>,
    /// 命中累计风险分。
    #[serde(default = "default_custom_score")]
    pub score: u32,
    /// 严重级别（用于日志与运营分级）。
    #[serde(default)]
    pub severity: WafSeverity,
    /// 命中说明（仅用于日志，不直接返回给客户端）。
    #[serde(default)]
    pub message: Option<String>,
    /// 规则标签。
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 误报例外白名单。
///
/// 仅豁免指定规则在指定来源/字段上的命中，不关闭其他规则。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WafExclusion {
    /// 被豁免的规则 ID 列表（内置规则 ID 或自定义规则 ID）。
    pub rule_ids: Vec<String>,
    /// 例外作用的请求来源。
    pub target: WafTarget,
    /// 可选字段名：Query 参数名、Header 名、Cookie 名或表单/JSON 字段名；
    /// 省略时豁免该来源上的全部命中。
    #[serde(default)]
    pub name: Option<String>,
}

/// 自动封禁在 Redis 故障时的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WafBanFailurePolicy {
    /// 故障时放行（优先保证业务可用，默认）。
    #[default]
    FailOpen,
    /// 故障时拒绝（强安全边界场景）。
    FailClosed,
}

/// 高频攻击 IP 自动动态封禁配置。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WafAutoBanConfig {
    /// Redis 键命名空间（区分不同路由/环境的封禁状态）。
    #[serde(default = "default_ban_namespace")]
    pub namespace: String,
    /// 单次 Redis 操作超时（毫秒）。
    #[serde(default = "default_ban_timeout_ms")]
    pub timeout_ms: u64,
    /// 攻击分统计窗口（秒）。
    #[serde(default = "default_ban_window_secs")]
    pub window_secs: u64,
    /// 窗口内累计风险分达到该值即触发封禁。
    #[serde(default = "default_ban_trigger_score")]
    pub trigger_score: u32,
    /// 单次封禁时长（秒）。
    #[serde(default = "default_ban_secs")]
    pub ban_secs: u64,
    /// 本地封禁状态缓存 TTL（秒），降低每请求 Redis 查询压力。
    #[serde(default = "default_ban_cache_ttl_secs")]
    pub cache_ttl_secs: u64,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头（默认 false）。
    #[serde(default)]
    pub trust_x_forwarded_for: bool,
    /// 可信反向代理 IP/CIDR 列表；开启代理头信任时必填且非空。
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// 永不封禁的客户端 IP/CIDR 白名单。
    #[serde(default)]
    pub whitelist: Vec<String>,
    /// Redis 故障时的降级策略。
    #[serde(default)]
    pub failure_policy: WafBanFailurePolicy,
}

/// Waf 插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct WafConfig {
    /// 启用的内置规则集，默认全部启用。
    #[serde(default = "default_all_rules")]
    pub rules: Vec<WafRule>,
    /// 检测模式：Block（拦截）或 Detect（仅日志记录不拦截）。
    #[serde(default)]
    pub mode: WafMode,
    /// 拦截时的 HTTP 状态码，默认 403。
    #[serde(default = "default_403")]
    pub reject_status: u16,
    /// 是否检查请求体，默认 true。
    #[serde(default = "crate::default_true")]
    pub inspect_body: bool,
    /// 请求体检查的最大大小（字节），默认 64KB。
    #[serde(default = "default_64kb")]
    pub body_limit: usize,
    /// 自定义检测规则列表。
    #[serde(default)]
    pub custom_rules: Vec<WafCustomRule>,
    /// 误报例外白名单列表。
    #[serde(default)]
    pub exclusions: Vec<WafExclusion>,
    /// 异常评分拦截阈值，累计风险分达到该值触发拦截。
    #[serde(default = "default_anomaly_threshold")]
    pub anomaly_threshold: u32,
    /// 高频攻击 IP 自动动态封禁配置；未配置则不启用。
    #[serde(default)]
    pub auto_ban: Option<WafAutoBanConfig>,
}

impl Default for WafConfig {
    fn default() -> Self {
        Self {
            rules: default_all_rules(),
            mode: WafMode::Block,
            reject_status: default_403(),
            inspect_body: true,
            body_limit: default_64kb(),
            custom_rules: Vec::new(),
            exclusions: Vec::new(),
            anomaly_threshold: default_anomaly_threshold(),
            auto_ban: None,
        }
    }
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "Waf",
    title: "Web 应用防火墙 (Waf)",
    description: "多轮解码归一化、纯 Rust 词法与结构检测，默认启用 CRS 来源的高置信度规则子集，覆盖 SQL 注入、XSS、路径穿越、命令注入、协议违规、扫描器识别、PHP/Java 与通用注入，支持细粒度例外白名单、异常评分与 Redis 动态封禁。",
    category: "security",
};

/// 自定义规则数量上限，防止超大规则集拖慢配置热更新与热路径扫描。
pub const MAX_CUSTOM_RULES: usize = 256;
/// 单条自定义规则正则最大字节长度。
pub const MAX_CUSTOM_PATTERN_BYTES: usize = 4096;
/// 例外白名单数量上限。
pub const MAX_EXCLUSIONS: usize = 256;
/// 单条规则或字段标识最大长度。
const MAX_IDENTIFIER_BYTES: usize = 64;

/// 校验指定分组的全部内置规则正则均可编译。
///
/// # Errors
/// 任一内置正则编译失败时返回包含规则 ID 的中文错误。
pub fn validate_waf_rule(rule: &WafRule) -> anyhow::Result<()> {
    for builtin in builtin_rules_for_group(*rule) {
        if let WafBuiltinMatcher::Regex(pattern) = builtin.matcher {
            regex::bytes::RegexBuilder::new(pattern)
                .unicode(false)
                .build()
                .map_err(|error| {
                    anyhow::anyhow!(
                        "编译 WAF 内置规则 [{}] 字节正则失败: {:?}",
                        builtin.id,
                        error
                    )
                })?;
        }
    }
    Ok(())
}

/// 校验自定义规则集合：ID 唯一、不与内置规则冲突、正则可编译且规模受控。
///
/// # Errors
/// 规则数量超限、ID 非法/重复/冲突、正则非法或分值越界时返回中文错误。
pub fn validate_custom_rules(
    custom_rules: &[WafCustomRule],
    builtin_ids: &HashSet<&'static str>,
) -> anyhow::Result<HashSet<String>> {
    if custom_rules.len() > MAX_CUSTOM_RULES {
        anyhow::bail!(
            "Waf 自定义规则数量 {} 超过上限 {}",
            custom_rules.len(),
            MAX_CUSTOM_RULES
        );
    }
    let mut seen = HashSet::with_capacity(custom_rules.len());
    for rule in custom_rules {
        if rule.id.trim().is_empty() || rule.id.len() > MAX_IDENTIFIER_BYTES {
            anyhow::bail!(
                "Waf 自定义规则 ID 非法（长度必须在 1..={} 字节范围内）: {:?}",
                MAX_IDENTIFIER_BYTES,
                rule.id
            );
        }
        if builtin_ids.contains(rule.id.as_str()) {
            anyhow::bail!("Waf 自定义规则 ID [{}] 与内置规则冲突", rule.id);
        }
        if !seen.insert(rule.id.clone()) {
            anyhow::bail!("Waf 自定义规则 ID [{}] 重复", rule.id);
        }
        if rule.pattern.is_empty() || rule.pattern.len() > MAX_CUSTOM_PATTERN_BYTES {
            anyhow::bail!(
                "Waf 自定义规则 [{}] 正则长度必须在 1..={} 字节范围内",
                rule.id,
                MAX_CUSTOM_PATTERN_BYTES
            );
        }
        regex::bytes::RegexBuilder::new(&rule.pattern)
            .unicode(false)
            .build()
            .map_err(|e| anyhow::anyhow!("编译 Waf 自定义规则 [{}] 正则失败: {:?}", rule.id, e))?;
        if rule.targets.is_empty() {
            anyhow::bail!("Waf 自定义规则 [{}] 的 targets 不能为空", rule.id);
        }
        if !(1..=1000).contains(&rule.score) {
            anyhow::bail!(
                "Waf 自定义规则 [{}] 的 score 必须在 1..=1000 范围内",
                rule.id
            );
        }
        if let Some(message) = &rule.message
            && message.len() > 512
        {
            anyhow::bail!(
                "Waf 自定义规则 [{}] 的 message 长度不能超过 512 字节",
                rule.id
            );
        }
        for tag in &rule.tags {
            if tag.trim().is_empty() || tag.len() > MAX_IDENTIFIER_BYTES {
                anyhow::bail!(
                    "Waf 自定义规则 [{}] 的 tag 长度必须在 1..={} 字节范围内",
                    rule.id,
                    MAX_IDENTIFIER_BYTES
                );
            }
        }
    }
    Ok(seen)
}

/// 校验例外白名单：规则引用必须存在且字段名合法。
///
/// # Errors
/// 例外数量超限、规则 ID 为空或不存在、字段名非法时返回中文错误。
pub fn validate_exclusions(
    exclusions: &[WafExclusion],
    known_rule_ids: &HashSet<&str>,
) -> anyhow::Result<()> {
    if exclusions.len() > MAX_EXCLUSIONS {
        anyhow::bail!(
            "Waf 例外白名单数量 {} 超过上限 {}",
            exclusions.len(),
            MAX_EXCLUSIONS
        );
    }
    for exclusion in exclusions {
        if exclusion.rule_ids.is_empty() {
            anyhow::bail!("Waf 例外白名单的 rule_ids 不能为空");
        }
        for rule_id in &exclusion.rule_ids {
            if rule_id.trim().is_empty() || !known_rule_ids.contains(rule_id.as_str()) {
                anyhow::bail!("Waf 例外白名单引用了未知规则 ID [{}]", rule_id);
            }
        }
        if let Some(name) = &exclusion.name {
            if name.trim().is_empty() || name.len() > 128 {
                anyhow::bail!("Waf 例外白名单字段名长度必须在 1..=128 字节范围内");
            }
            if exclusion.target == WafTarget::Path {
                anyhow::bail!("Waf 路径来源例外不支持指定字段 name，请移除 name 字段");
            }
        }
    }
    Ok(())
}

/// 校验自动封禁配置参数与 IP/CIDR 列表合法性。
///
/// # Errors
/// 命名空间非法、阈值/时长越界或 IP/CIDR 文案解析失败时返回中文错误。
pub fn validate_auto_ban(config: &WafAutoBanConfig) -> anyhow::Result<()> {
    if config.namespace.trim().is_empty() || config.namespace.len() > MAX_IDENTIFIER_BYTES {
        anyhow::bail!(
            "Waf auto_ban.namespace 长度必须在 1..={} 字节范围内",
            MAX_IDENTIFIER_BYTES
        );
    }
    if config.timeout_ms == 0 || config.timeout_ms > 5000 {
        anyhow::bail!(
            "Waf auto_ban.timeout_ms ({}) 必须在 1..=5000 范围内",
            config.timeout_ms
        );
    }
    if config.window_secs == 0 || config.window_secs > 86_400 {
        anyhow::bail!(
            "Waf auto_ban.window_secs ({}) 必须在 1..=86400 范围内",
            config.window_secs
        );
    }
    if config.trigger_score == 0 || config.trigger_score > 1_000_000 {
        anyhow::bail!(
            "Waf auto_ban.trigger_score ({}) 必须在 1..=1000000 范围内",
            config.trigger_score
        );
    }
    if config.ban_secs == 0 || config.ban_secs > 2_592_000 {
        anyhow::bail!(
            "Waf auto_ban.ban_secs ({}) 必须在 1..=2592000 范围内",
            config.ban_secs
        );
    }
    if config.cache_ttl_secs == 0 || config.cache_ttl_secs > 300 {
        anyhow::bail!(
            "Waf auto_ban.cache_ttl_secs ({}) 必须在 1..=300 范围内",
            config.cache_ttl_secs
        );
    }
    parse_trusted_proxies(config.trust_x_forwarded_for, &config.trusted_proxies)
        .map_err(|error| anyhow::anyhow!("Waf auto_ban.trusted_proxies 非法: {error}"))?;
    for pattern in &config.whitelist {
        parse_ip_pattern(pattern)
            .map_err(|error| anyhow::anyhow!("Waf auto_ban.whitelist [{pattern}] 非法: {error}"))?;
    }
    Ok(())
}

/// 校验 Waf 配置全部字段与规则合法性。
///
/// # Errors
/// 状态码/阈值/请求体上限越界、自定义规则或例外配置非法、自动封禁参数非法时返回中文错误。
pub fn validate_waf_config(config: &WafConfig) -> anyhow::Result<()> {
    if !(200..=599).contains(&config.reject_status) {
        anyhow::bail!(
            "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
            config.reject_status
        );
    }
    if config.body_limit == 0 {
        anyhow::bail!("Waf body_limit 不能为 0");
    }
    if config.anomaly_threshold == 0 || config.anomaly_threshold > 1_000_000 {
        anyhow::bail!(
            "Waf anomaly_threshold ({}) 必须在 1..=1000000 范围内",
            config.anomaly_threshold
        );
    }
    for rule in &config.rules {
        validate_waf_rule(rule)?;
    }
    if config.mode == WafMode::Detect && config.auto_ban.is_some() {
        anyhow::bail!("Waf mode=Detect 仅记录不拦截，不得同时配置 auto_ban 自动封禁");
    }
    let builtin_ids = builtin_known_rule_ids();
    let custom_ids = validate_custom_rules(&config.custom_rules, &builtin_ids)?;
    let mut known_rule_ids: HashSet<&str> = builtin_ids.into_iter().collect();
    known_rule_ids.extend(custom_ids.iter().map(String::as_str));
    validate_exclusions(&config.exclusions, &known_rule_ids)?;
    if let Some(auto_ban) = &config.auto_ban {
        validate_auto_ban(auto_ban)?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 Waf 配置。
///
/// # Errors
/// 配置反序列化失败或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: WafConfig = parse_plugin_config::<WafConfig>(args)?;
    validate_waf_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_enable_all_rules_and_body_scan() {
        let config: WafConfig = serde_json::from_value(json!({})).expect("默认配置应可解析");
        assert_eq!(config.rules, default_all_rules());
        assert_eq!(config.mode, WafMode::Block);
        assert_eq!(config.reject_status, 403);
        assert!(config.inspect_body);
        assert_eq!(config.body_limit, 64 * 1024);
        assert_eq!(config.anomaly_threshold, 10);
        assert!(config.auto_ban.is_none());
        validate_waf_config(&config).expect("默认配置必须通过校验");
    }

    #[test]
    fn rejects_invalid_custom_rule_and_unknown_exclusion() {
        let mut config = WafConfig::default();
        config.custom_rules.push(WafCustomRule {
            id: "bad-regex".to_string(),
            pattern: "(".to_string(),
            targets: default_all_targets(),
            score: 5,
            severity: WafSeverity::High,
            message: None,
            tags: Vec::new(),
        });
        assert!(validate_waf_config(&config).is_err());

        let mut config = WafConfig::default();
        config.exclusions.push(WafExclusion {
            rule_ids: vec!["NotExists".to_string()],
            target: WafTarget::Query,
            name: Some("q".to_string()),
        });
        assert!(validate_waf_config(&config).is_err());
    }

    #[test]
    fn rejects_detect_mode_with_auto_ban() {
        let config = WafConfig {
            mode: WafMode::Detect,
            auto_ban: Some(WafAutoBanConfig {
                namespace: default_ban_namespace(),
                timeout_ms: default_ban_timeout_ms(),
                window_secs: default_ban_window_secs(),
                trigger_score: default_ban_trigger_score(),
                ban_secs: default_ban_secs(),
                cache_ttl_secs: default_ban_cache_ttl_secs(),
                trust_x_forwarded_for: false,
                trusted_proxies: Vec::new(),
                whitelist: Vec::new(),
                failure_policy: WafBanFailurePolicy::FailOpen,
            }),
            ..WafConfig::default()
        };
        assert!(validate_waf_config(&config).is_err());
    }

    #[test]
    fn validates_concrete_builtin_ids_and_rejects_collisions() {
        let mut config = WafConfig::default();
        config.exclusions.push(WafExclusion {
            rule_ids: vec!["913100".to_string(), "SqlInjection".to_string()],
            target: WafTarget::Header,
            name: Some("user-agent".to_string()),
        });
        validate_waf_config(&config).expect("具体内置规则 ID 与分组 ID 都应可豁免");

        let mut config = WafConfig::default();
        config.custom_rules.push(WafCustomRule {
            id: "942140".to_string(),
            pattern: "marker".to_string(),
            targets: default_all_targets(),
            score: 10,
            severity: WafSeverity::High,
            message: None,
            tags: Vec::new(),
        });
        assert!(
            validate_waf_config(&config).is_err(),
            "自定义规则 ID 不得与具体内置规则冲突"
        );
    }

    #[test]
    fn validates_all_builtin_regex_patterns_compile() {
        for rule in WAF_BUILTIN_RULES {
            if let WafBuiltinMatcher::Regex(pattern) = rule.matcher {
                regex::bytes::RegexBuilder::new(pattern)
                    .unicode(false)
                    .build()
                    .unwrap_or_else(|error| {
                        panic!("内置规则 [{}] 正则编译失败: {:?}", rule.id, error)
                    });
            }
        }
        for group in default_all_rules() {
            validate_waf_rule(&group).expect("默认分组内置正则应可编译");
        }
    }

    #[test]
    fn validates_auto_ban_proxy_and_whitelist() {
        let mut config = WafConfig {
            auto_ban: Some(WafAutoBanConfig {
                namespace: "edge".to_string(),
                timeout_ms: 30,
                window_secs: 60,
                trigger_score: 30,
                ban_secs: 300,
                cache_ttl_secs: 5,
                trust_x_forwarded_for: true,
                trusted_proxies: vec!["10.0.0.0/8".to_string()],
                whitelist: vec!["127.0.0.1".to_string(), "192.168.0.0/16".to_string()],
                failure_policy: WafBanFailurePolicy::FailOpen,
            }),
            ..WafConfig::default()
        };
        validate_waf_config(&config).expect("合法自动封禁配置应通过校验");

        if let Some(auto_ban) = config.auto_ban.as_mut() {
            auto_ban.whitelist.push("not-an-ip".to_string());
        }
        assert!(validate_waf_config(&config).is_err());
    }
}
