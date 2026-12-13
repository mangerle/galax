use crate::body_collector::BodyBufferCollector;
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use galax_model::url_util::{percent_decode, percent_decode_preserving_plus};
use pingora::proxy::Session;
use regex::RegexSet;
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::Arc;

/// 多轮 URL 解码检测最大轮数：覆盖常见双重/三重编码绕过，同时防止大请求体陷入 CPU 放大。
const MAX_DECODE_ROUNDS: usize = 3;
/// 拦截日志回显片段的最大字节长度，防止超长载荷打爆日志存储。
const MAX_LOG_SNIPPET_BYTES: usize = 128;
/// 请求体大于该阈值时将多轮 URL 解码与 RegexSet 扫描卸载到 `spawn_blocking`，避免阻塞 Tokio Worker。
const WAF_BODY_OFFLOAD_THRESHOLD: usize = 8 * 1024;

/// 判断请求头名称是否属于认证/会话敏感头，命中时禁止在拦截日志中明文输出头值。
fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("set-cookie")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("x-auth-token")
        || name.eq_ignore_ascii_case("x-access-token")
}

/// 按 UTF-8 字符边界安全截断日志片段，防止超长载荷写满日志。
fn redact_for_log(value: &str) -> Cow<'_, str> {
    if value.len() <= MAX_LOG_SNIPPET_BYTES {
        return Cow::Borrowed(value);
    }
    let mut end = MAX_LOG_SNIPPET_BYTES;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{}...(truncated)", &value[..end]))
}

/// 对请求头值进行日志安全脱敏：敏感头一律替换为 `[REDACTED]`，其余头做安全截断。
fn redact_header_for_log<'a>(name: &str, value: &'a str) -> Cow<'a, str> {
    if is_sensitive_header(name) {
        Cow::Borrowed("[REDACTED]")
    } else {
        redact_for_log(value)
    }
}

use crate::impls::default_403;

fn default_64kb() -> usize {
    64 * 1024 // 默认 64KB
}

fn default_all_rules() -> Vec<WafRule> {
    vec![
        WafRule::SqlInjection,
        WafRule::Xss,
        WafRule::PathTraversal,
        WafRule::CommandInjection,
        WafRule::ProtocolViolation,
    ]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeMode {
    PercentOnly,
    FormEncoded,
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
    /// 是否检查请求体，默认 false（仅检查 URL + Headers）
    #[serde(default)]
    pub inspect_body: bool,
    /// 请求体检查的最大大小（字节），默认 64KB
    #[serde(default = "default_64kb")]
    pub body_limit: usize,
}

/// 暂存在 PluginCtx 中的 WAF 请求体状态
struct WafBodyState {
    collector: BodyBufferCollector,
}

struct CompiledWafRules {
    rules: Vec<WafRule>,
    regex_set: RegexSet,
}

impl CompiledWafRules {
    fn inspect_text(&self, text: &str) -> Option<WafRule> {
        if text.is_empty() {
            return None;
        }
        let matches = self.regex_set.matches(text);
        matches
            .into_iter()
            .next()
            .and_then(|idx| self.rules.get(idx).copied())
    }

    fn inspect_normalized_with_mode(&self, text: &str, mode: DecodeMode) -> Option<WafRule> {
        if let Some(rule) = self.inspect_text(text) {
            return Some(rule);
        }
        let needs_decode = match mode {
            DecodeMode::PercentOnly => text.contains('%'),
            DecodeMode::FormEncoded => text.contains('%') || text.contains('+'),
        };
        if !needs_decode {
            return None;
        }
        let mut current = text.to_string();
        for _ in 0..MAX_DECODE_ROUNDS {
            let decoded = match mode {
                DecodeMode::PercentOnly => percent_decode_preserving_plus(&current),
                DecodeMode::FormEncoded => percent_decode(&current),
            };
            if decoded == current {
                break;
            }
            if let Some(rule) = self.inspect_text(&decoded) {
                return Some(rule);
            }
            current = decoded;
        }
        None
    }
}

/// WafLite 插件：扫描常见 Web 攻击向量，拦截 SQL 注入、XSS、路径穿越等。
pub struct WafLitePlugin {
    compiled: Arc<CompiledWafRules>,
    mode: WafMode,
    reject_status: u16,
    inspect_body: bool,
    body_limit: usize,
    body_budget: BodyBudgetCell,
}

impl WafLitePlugin {
    pub fn new(config: WafLiteConfig) -> anyhow::Result<Self> {
        if !(200..=599).contains(&config.reject_status) {
            anyhow::bail!(
                "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
                config.reject_status
            );
        }

        if config.body_limit == 0 {
            anyhow::bail!("body_limit 不能为 0");
        }

        let patterns: Vec<&str> = config.rules.iter().map(|r| r.pattern()).collect();
        let regex_set = RegexSet::new(&patterns)
            .map_err(|e| anyhow::anyhow!("编译 WAF 正则规则集失败: {:?}", e))?;

        Ok(Self {
            compiled: Arc::new(CompiledWafRules {
                rules: config.rules,
                regex_set,
            }),
            mode: config.mode,
            reject_status: config.reject_status,
            inspect_body: config.inspect_body,
            body_limit: config.body_limit,
            body_budget: BodyBudgetCell::default(),
        })
    }

    fn inspect_normalized_with_mode(&self, text: &str, mode: DecodeMode) -> Option<WafRule> {
        self.compiled.inspect_normalized_with_mode(text, mode)
    }

    #[cfg(test)]
    fn inspect_text(&self, text: &str) -> Option<WafRule> {
        self.compiled.inspect_text(text)
    }

    #[cfg(test)]
    fn inspect_normalized(&self, text: &str) -> Option<WafRule> {
        self.inspect_normalized_with_mode(text, DecodeMode::FormEncoded)
    }

    fn apply_body_inspection_result(
        full_bytes: Bytes,
        hit_rule: Option<WafRule>,
        mode: WafMode,
        reject_status: u16,
        body: &mut Option<Bytes>,
    ) -> PluginAction {
        if let Some(rule) = hit_rule {
            log::warn!(
                "WafLite 触发规则 [{}] 于请求体数据, mode={:?}",
                rule.name(),
                mode
            );
            if mode == WafMode::Block {
                return PluginAction::reject(
                    reject_status,
                    "WAF_BLOCKED",
                    &format!("请求体包含恶意内容被 Web 防火墙拦截: 命中 {}", rule.name()),
                );
            }
        }
        *body = Some(full_bytes);
        PluginAction::Continue
    }

    /// 核心分块过滤与安全扫描逻辑（解耦 Session 依赖便于测试与复用）
    pub fn process_body_chunk(
        &self,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<WafBodyState>() else {
            return Ok(PluginAction::Continue);
        };

        let full_bytes = match state
            .collector
            .drive_or_reject("WafLite", body, end_of_stream)
        {
            crate::BodyCollectStep::Buffering => return Ok(PluginAction::Continue),
            crate::BodyCollectStep::ShortCircuit(action) => return Ok(action),
            crate::BodyCollectStep::Completed(bytes) => bytes,
        };
        if full_bytes.is_empty() {
            return Ok(PluginAction::Continue);
        }
        let text = String::from_utf8_lossy(&full_bytes);
        let hit_rule = self
            .compiled
            .inspect_normalized_with_mode(&text, DecodeMode::FormEncoded);
        Ok(Self::apply_body_inspection_result(
            full_bytes,
            hit_rule,
            self.mode,
            self.reject_status,
            body,
        ))
    }
}
impl GatewayPlugin for WafLitePlugin {
    fn name(&self) -> &'static str {
        "WafLite"
    }

    fn phases(&self) -> PluginPhases {
        if self.inspect_body {
            PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
        } else {
            PluginPhases::REQUEST_FILTER
        }
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let req_header = session.req_header();

            // 1. 扫描 URI 路径(原始 + 快速判定 URL 解码输入规范化，防御 %2e%2e 等编码绕过)
            let raw_path = req_header.uri.path();
            if let Some(rule) = self.inspect_normalized_with_mode(raw_path, DecodeMode::PercentOnly)
            {
                log::warn!(
                    "WafLite 触发规则 [{}] 于 URI 路径: {}, mode={:?}",
                    rule.name(),
                    raw_path,
                    self.mode
                );
                if self.mode == WafMode::Block {
                    return Ok(PluginAction::reject(
                        self.reject_status,
                        "WAF_BLOCKED",
                        &format!("请求被 Web 防火墙拦截: 命中 {}", rule.name()),
                    ));
                }
            }

            // 2. 扫描 Query 参数(原始 + 快速判定 URL 解码输入规范化，防御 %3Cscript%3E 等编码绕过)
            if let Some(query) = req_header.uri.query()
                && let Some(rule) =
                    self.inspect_normalized_with_mode(query, DecodeMode::FormEncoded)
            {
                log::warn!(
                    "WafLite 触发规则 [{}] 于 Query 参数: {}, mode={:?}",
                    rule.name(),
                    redact_for_log(query),
                    self.mode
                );
                if self.mode == WafMode::Block {
                    return Ok(PluginAction::reject(
                        self.reject_status,
                        "WAF_BLOCKED",
                        &format!("请求被 Web 防火墙拦截: 命中 {}", rule.name()),
                    ));
                }
            }

            // 3. 扫描请求头(包含 Referer/User-Agent 等可能携带 URL 编码载荷的请求头)
            for (name, value) in req_header.headers.iter() {
                if let Ok(v_str) = value.to_str()
                    && let Some(rule) =
                        self.inspect_normalized_with_mode(v_str, DecodeMode::PercentOnly)
                {
                    log::warn!(
                        "WafLite 触发规则 [{}] 于 Header [{}]: {}, mode={:?}",
                        rule.name(),
                        name,
                        redact_header_for_log(name.as_str(), v_str),
                        self.mode
                    );
                    if self.mode == WafMode::Block {
                        return Ok(PluginAction::reject(
                            self.reject_status,
                            "WAF_BLOCKED",
                            &format!("请求被 Web 防火墙拦截: 命中 {}", rule.name()),
                        ));
                    }
                }
            }

            // 4. 请求体检查初始化
            if self.inspect_body {
                let content_type = req_header
                    .headers
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();

                // 二进制与文件上传跳过请求体扫描 (问题 14)，零堆分配 ASCII 忽略大小写匹配
                let starts_ci = |prefix: &str| {
                    content_type.len() >= prefix.len()
                        && content_type.as_bytes()[..prefix.len()]
                            .eq_ignore_ascii_case(prefix.as_bytes())
                };
                let is_binary = starts_ci("multipart/")
                    || starts_ci("application/octet-stream")
                    || starts_ci("image/")
                    || starts_ci("audio/")
                    || starts_ci("video/");

                if !is_binary {
                    let state = WafBodyState {
                        collector: BodyBufferCollector::with_budget(
                            self.body_limit,
                            self.body_budget.get(),
                        ),
                    };
                    ctx.set_state(state);
                }
            }

            Ok(PluginAction::Continue)
        })())
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let full_bytes = {
            let Some(state) = ctx.get_state_mut::<WafBodyState>() else {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            };
            match state
                .collector
                .drive_or_reject("WafLite", body, end_of_stream)
            {
                crate::BodyCollectStep::Buffering => {
                    return HookOutput::Ready(Ok(PluginAction::Continue));
                }
                crate::BodyCollectStep::ShortCircuit(action) => {
                    return HookOutput::Ready(Ok(action));
                }
                crate::BodyCollectStep::Completed(bytes) => bytes,
            }
        };
        if full_bytes.is_empty() {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }

        if full_bytes.len() > WAF_BODY_OFFLOAD_THRESHOLD {
            let compiled = Arc::clone(&self.compiled);
            let mode = self.mode;
            let reject_status = self.reject_status;
            return HookOutput::pending(async move {
                let bytes_for_scan = full_bytes.clone();
                let hit_rule = tokio::task::spawn_blocking(move || {
                    let text = String::from_utf8_lossy(&bytes_for_scan);
                    compiled.inspect_normalized_with_mode(&text, DecodeMode::FormEncoded)
                })
                .await
                .map_err(|error| {
                    crate::PluginError::from_anyhow(
                        "WafLite",
                        "等待 WAF 请求体检测任务",
                        anyhow::Error::new(error),
                    )
                })?;
                Ok(Self::apply_body_inspection_result(
                    full_bytes,
                    hit_rule,
                    mode,
                    reject_status,
                    body,
                ))
            });
        }

        let text = String::from_utf8_lossy(&full_bytes);
        let hit_rule = self
            .compiled
            .inspect_normalized_with_mode(&text, DecodeMode::FormEncoded);
        HookOutput::Ready(Ok(Self::apply_body_inspection_result(
            full_bytes,
            hit_rule,
            self.mode,
            self.reject_status,
            body,
        )))
    }
}

impl GatewayPluginWithConfig for WafLitePlugin {
    type Config = WafLiteConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        if !(200..=599).contains(&config.reject_status) {
            return Err(anyhow::anyhow!(
                "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
                config.reject_status
            )
            .into());
        }
        if config.body_limit == 0 {
            return Err(anyhow::anyhow!("body_limit 不能为 0").into());
        }
        let patterns: Vec<&str> = config.rules.iter().map(|rule| rule.pattern()).collect();
        RegexSet::new(&patterns)
            .map_err(|e| anyhow::anyhow!("编译 WAF 正则规则集失败: {:?}", e))?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    WafLitePlugin,
    "WafLite",
    "轻量应用防火墙 (WafLite)",
    "深度扫描 URI 路径、参数、请求头与请求体，高效拦截 SQL 注入、XSS、目录穿越、命令注入等常见攻击。",
    "security"
);

#[cfg(test)]
mod tests;
