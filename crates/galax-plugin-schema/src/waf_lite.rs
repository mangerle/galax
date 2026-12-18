//! WafLite 插件配置类型、展示元数据与纯配置校验。

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// 请求体检查默认上限（64KB）。
pub fn default_64kb() -> usize {
    64 * 1024 // 默认 64KB
}

/// 默认启用全部 WAF 检测规则。
pub fn default_all_rules() -> Vec<WafRule> {
    vec![
        WafRule::SqlInjection,
        WafRule::Xss,
        WafRule::PathTraversal,
        WafRule::CommandInjection,
        WafRule::ProtocolViolation,
    ]
}

/// 拦截状态码默认值 403。
pub fn default_403() -> u16 {
    403
}

/// WAF 规则枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum WafRule {
    SqlInjection,
    Xss,
    PathTraversal,
    CommandInjection,
    ProtocolViolation,
}

impl WafRule {
    pub fn name(&self) -> &'static str {
        match self {
            WafRule::SqlInjection => "SQL注入攻击 (SqlInjection)",
            WafRule::Xss => "跨站脚本攻击 (XSS)",
            WafRule::PathTraversal => "目录路径穿越 (PathTraversal)",
            WafRule::CommandInjection => "系统命令注入 (CommandInjection)",
            WafRule::ProtocolViolation => "协议走私/违规 (ProtocolViolation)",
        }
    }

    pub fn pattern(&self) -> &'static str {
        match self {
            WafRule::SqlInjection => {
                r"(?i)(union(\s+|\+|/\*.*?\*/|\()+select|or\s+1\s*=\s*1|;\s*drop\s+table|'\s*or\s*'|--\s*$|--\s+|exec(\s|\+)+(s|x)p\w+)"
            }
            WafRule::Xss => {
                r"(?i)(<script[\s/>]|javascript:|on\w+\s*=|data:text/html|<img[^>]+onerror|<svg[^>]+onload)"
            }
            WafRule::PathTraversal => r"(?i)(\.\./|\.\.\\|%2e%2e%2f|%2e%2e/|\.%2e/|%2e%2e%5c)",
            WafRule::CommandInjection => {
                r"(?i)(;\s*(cat|ls|whoami|id|nc|netcat|curl|wget|bash|sh|cmd|powershell)\b|\|\|\s*(cat|ls|whoami|id|nc|curl|wget|bash|sh|cmd|powershell)\b|&&\s*(cat|ls|whoami|id|nc|curl|wget|bash|sh|cmd|powershell)\b|\|\s*(cat|ls|whoami|id|nc|curl|wget|bash|sh|cmd|powershell)\b|`[^`]+`|\$\([^)]+\))"
            }
            WafRule::ProtocolViolation => r"(\r\n|\r|\n)(GET|POST|PUT|DELETE|HTTP/|Host:)",
        }
    }
}

/// WAF 检测模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
pub enum WafMode {
    #[default]
    Block,
    Detect,
}

/// WafLite 插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct WafLiteConfig {
    /// 启用的检测规则集，默认全部启用
    #[serde(default = "default_all_rules")]
    pub rules: Vec<WafRule>,
    /// 检测模式：Block（拦截）或 Detect（仅日志记录不拦截）
    #[serde(default)]
    pub mode: WafMode,
    /// 拦截时的 HTTP 状态码，默认 403
    #[serde(default = "default_403")]
    pub reject_status: u16,
    /// 是否检查请求体，默认 true（请求体是常见攻击面，默认仅检查 URL + Headers 会留下绕过空间）
    #[serde(default = "crate::default_true")]
    pub inspect_body: bool,
    /// 请求体检查的最大大小（字节），默认 64KB
    #[serde(default = "default_64kb")]
    pub body_limit: usize,
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "WafLite",
    title: "轻量应用防火墙 (WafLite)",
    description: "深度扫描 URI 路径、参数、请求头与请求体，高效拦截 SQL 注入、XSS、目录穿越、命令注入等常见攻击。",
    category: "security",
};

/// 校验单条 WAF 规则对应的字节正则可编译。
///
/// # Errors
/// 规则正则表达式编译失败时返回中文错误。
pub fn validate_waf_rule(rule: &WafRule) -> anyhow::Result<()> {
    regex::bytes::RegexBuilder::new(rule.pattern())
        .unicode(false)
        .build()
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("编译 WAF 字节正则 [{:?}] 失败: {:?}", rule, e))
}

/// 校验 WafLite 配置字段与规则合法性。
///
/// # Errors
/// 状态码越界、`body_limit` 为 0 或任一规则正则编译失败时返回中文错误。
pub fn validate_waf_lite_config(config: &WafLiteConfig) -> anyhow::Result<()> {
    if !(200..=599).contains(&config.reject_status) {
        anyhow::bail!(
            "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
            config.reject_status
        );
    }
    if config.body_limit == 0 {
        anyhow::bail!("body_limit 不能为 0");
    }
    for rule in &config.rules {
        validate_waf_rule(rule)?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 WafLite 配置。
///
/// # Errors
/// 配置反序列化失败或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: WafLiteConfig = parse_plugin_config::<WafLiteConfig>(args)?;
    validate_waf_lite_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
