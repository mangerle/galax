use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
use bytes::Bytes;
use galax_common::url_util::percent_decode;
use pingora::proxy::Session;
use regex::RegexSet;
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::Arc;

/// 多轮 URL 解码检测最大轮数：覆盖常见双重/三重编码绕过，同时防止大请求体陷入 CPU 放大。
const MAX_DECODE_ROUNDS: usize = 3;
/// 拦截日志回显片段的最大字节长度，防止超长载荷打爆日志存储。
const MAX_LOG_SNIPPET_BYTES: usize = 128;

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

fn default_403() -> u16 {
    403
}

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
                r"(?i)(union(\s+|/\*.*?\*/|\()+select|or\s+1\s*=\s*1|;\s*drop\s+table|'\s*or\s*'|--\s*$|--\s+|exec(\s|\+)+(s|x)p\w+)"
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
    /// 是否检查请求体，默认 false（仅检查 URL + Headers）
    #[serde(default)]
    pub inspect_body: bool,
    /// 请求体检查的最大大小（字节），默认 64KB
    #[serde(default = "default_64kb")]
    pub body_limit: usize,
}

/// 暂存在 GatewayCtx 中的 WAF 请求体状态
struct WafBodyState {
    collector: BodyBufferCollector,
}

/// WafLite 插件：扫描常见 Web 攻击向量，拦截 SQL 注入、XSS、路径穿越等。
pub struct WafLitePlugin {
    rules: Vec<WafRule>,
    regex_set: RegexSet,
    mode: WafMode,
    reject_status: u16,
    inspect_body: bool,
    body_limit: usize,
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
            rules: config.rules,
            regex_set,
            mode: config.mode,
            reject_status: config.reject_status,
            inspect_body: config.inspect_body,
            body_limit: config.body_limit,
        })
    }

    /// 检查字符串是否匹配任意规则，若匹配返回第一个命中的规则
    fn inspect_text(&self, text: &str) -> Option<WafRule> {
        if text.is_empty() {
            return None;
        }
        let matches = self.regex_set.matches(text);
        if let Some(idx) = matches.into_iter().next() {
            self.rules.get(idx).copied()
        } else {
            None
        }
    }

    /// 对输入文本进行检测，若包含 '%' 或 '+' 则执行多轮 URL 解码规范化检测（最多 `MAX_DECODE_ROUNDS` 轮迭代或到达不动点，兼顾嵌套编码绕过防护与防 CPU 放大）
    fn inspect_normalized(&self, text: &str) -> Option<WafRule> {
        if let Some(rule) = self.inspect_text(text) {
            return Some(rule);
        }
        if text.contains('%') || text.contains('+') {
            let mut current = text.to_string();
            for _ in 0..MAX_DECODE_ROUNDS {
                let decoded = percent_decode(&current);
                if decoded == current {
                    break;
                }
                if let Some(rule) = self.inspect_text(&decoded) {
                    return Some(rule);
                }
                current = decoded;
            }
        }
        None
    }

    /// 核心分块过滤与安全扫描逻辑（解耦 Session 依赖便于测试与复用）
    pub fn process_body_chunk(
        &self,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<WafBodyState>() else {
            return Ok(PluginAction::Continue);
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 中间块暂扣（*body 已为 None），避免恶意分块提前泄漏给上游
                Ok(PluginAction::Continue)
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "WafLite 拦截: 请求体大小 [{}] 超出 body_limit [{}] 上限，防 DoS 拦截",
                    current_len,
                    limit
                );
                Ok(PluginAction::reject(
                    413,
                    "Payload Too Large",
                    &format!("请求体大小超过安全扫描上限 ({} 字节)", limit),
                ))
            }
            BufferResult::Completed(full_bytes) => {
                if !full_bytes.is_empty() {
                    let text = String::from_utf8_lossy(&full_bytes);
                    if let Some(rule) = self.inspect_normalized(&text) {
                        log::warn!(
                            "WafLite 触发规则 [{}] 于请求体数据, mode={:?}",
                            rule.name(),
                            self.mode
                        );
                        if self.mode == WafMode::Block {
                            return Ok(PluginAction::reject(
                                self.reject_status,
                                "WAF_BLOCKED",
                                &format!(
                                    "请求体包含恶意内容被 Web 防火墙拦截: 命中 {}",
                                    rule.name()
                                ),
                            ));
                        }
                    }
                    // 检查通过，将收集到的完整请求体一次性放行发往上游
                    *body = Some(full_bytes);
                }
                Ok(PluginAction::Continue)
            }
        }
    }
}

#[async_trait]
impl GatewayPlugin for WafLitePlugin {
    fn name(&self) -> &str {
        "WafLite"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();

        // 1. 扫描 URI 路径(原始 + 快速判定 URL 解码输入规范化，防御 %2e%2e 等编码绕过)
        let raw_path = req_header.uri.path();
        if let Some(rule) = self.inspect_normalized(raw_path) {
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
        if let Some(query) = req_header.uri.query() {
            if let Some(rule) = self.inspect_normalized(query) {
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
        }

        // 3. 扫描请求头(包含 Referer/User-Agent 等可能携带 URL 编码载荷的请求头)
        for (name, value) in req_header.headers.iter() {
            if let Ok(v_str) = value.to_str() {
                if let Some(rule) = self.inspect_normalized(v_str) {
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
        }

        // 4. 请求体检查初始化
        if self.inspect_body {
            let content_type = req_header
                .headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();

            // 二进制与文件上传跳过请求体扫描 (问题 14)
            let ct_lower = content_type.to_lowercase();
            let is_binary = ct_lower.starts_with("multipart/")
                || ct_lower.starts_with("application/octet-stream")
                || ct_lower.starts_with("image/")
                || ct_lower.starts_with("audio/")
                || ct_lower.starts_with("video/");

            if !is_binary {
                let state = WafBodyState {
                    collector: BodyBufferCollector::new(self.body_limit),
                };
                ctx.set_state(state);
            }
        }

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        self.process_body_chunk(body, end_of_stream, ctx)
    }
}

impl GatewayPluginWithConfig for WafLitePlugin {
    type Config = WafLiteConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(WafLitePlugin, "WafLite");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_waf_lite_config_deserialization() {
        let json = serde_json::json!({
            "rules": ["SqlInjection", "Xss"],
            "mode": "Detect",
            "reject_status": 400,
            "inspect_body": true,
            "body_limit": 2048
        });
        let config: WafLiteConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.rules, vec![WafRule::SqlInjection, WafRule::Xss]);
        assert_eq!(config.mode, WafMode::Detect);
        assert_eq!(config.reject_status, 400);
        assert!(config.inspect_body);
        assert_eq!(config.body_limit, 2048);

        let plugin = WafLitePlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_waf_lite_detect_sqli() {
        let config = WafLiteConfig {
            rules: vec![WafRule::SqlInjection],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: false,
            body_limit: 1024,
        };
        let plugin = WafLitePlugin::new(config).unwrap();

        assert!(
            plugin
                .inspect_text("SELECT * FROM users WHERE 1=1")
                .is_none()
        );
        assert_eq!(
            plugin.inspect_text("admin' OR 1=1 --"),
            Some(WafRule::SqlInjection)
        );
        assert_eq!(
            plugin.inspect_text("1 UNION SELECT username, password FROM users"),
            Some(WafRule::SqlInjection)
        );
    }

    #[test]
    fn test_waf_lite_detect_xss() {
        let config = WafLiteConfig {
            rules: vec![WafRule::Xss],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: false,
            body_limit: 1024,
        };
        let plugin = WafLitePlugin::new(config).unwrap();

        assert_eq!(
            plugin.inspect_text("<script>alert(1)</script>"),
            Some(WafRule::Xss)
        );
        assert_eq!(
            plugin.inspect_text("<img src=x onerror=alert('xss')>"),
            Some(WafRule::Xss)
        );
        assert_eq!(
            plugin.inspect_text("javascript:void(0)"),
            Some(WafRule::Xss)
        );
        assert!(plugin.inspect_text("hello normal world").is_none());
    }

    #[test]
    fn test_waf_lite_detect_path_traversal() {
        let config = WafLiteConfig {
            rules: vec![WafRule::PathTraversal],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: false,
            body_limit: 1024,
        };
        let plugin = WafLitePlugin::new(config).unwrap();

        assert_eq!(
            plugin.inspect_text("/api/v1/../../etc/passwd"),
            Some(WafRule::PathTraversal)
        );
        assert_eq!(
            plugin.inspect_text("/static/%2e%2e/config.json"),
            Some(WafRule::PathTraversal)
        );
        assert!(plugin.inspect_text("/api/v1/users/list").is_none());
    }

    /// 回归:URL 编码的 Payload 在经过规范化解码后必须被正确识别拦截(防编码绕过)。
    #[test]
    fn test_waf_lite_detect_encoded_payloads() {
        let plugin = WafLitePlugin::new(WafLiteConfig {
            rules: vec![WafRule::Xss, WafRule::SqlInjection, WafRule::PathTraversal],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: false,
            body_limit: 1024,
        })
        .unwrap();

        // 包含 URL 编码的 Payload 经 inspect_normalized 自动解码识别
        assert_eq!(
            plugin.inspect_normalized("%3Cscript%3Ealert(1)%3C/script%3E"),
            Some(WafRule::Xss)
        );
        // 双重 URL 编码识别 (SEC-5)
        assert_eq!(
            plugin.inspect_normalized("%253Cscript%253Ealert(1)%253C/script%253E"),
            Some(WafRule::Xss)
        );
        assert_eq!(
            plugin.inspect_normalized("1%20union%20select%20*%20from%20users"),
            Some(WafRule::SqlInjection)
        );
        // 注释与函数包裹 SQL 注入变体
        assert_eq!(
            plugin.inspect_normalized("1 union/**/select 1,2,3"),
            Some(WafRule::SqlInjection)
        );
        assert_eq!(
            plugin.inspect_normalized("1 union(select 1,2,3)"),
            Some(WafRule::SqlInjection)
        );
        assert_eq!(
            plugin.inspect_normalized("%2E%2E%2F%2E%2E%2Fetc%2Fpasswd"),
            Some(WafRule::PathTraversal)
        );

        // 普通未编码安全字符串快速放行
        assert!(plugin.inspect_normalized("/api/v1/user/info").is_none());
        assert!(plugin.inspect_normalized("Hello World").is_none());
    }

    /// 回归:在流式分块场景下，未结束时暂扣分块，安全请求在尾部放行，恶意请求被拦截。
    #[test]
    fn test_waf_lite_body_chunk_buffering_and_blocking() {
        let plugin = WafLitePlugin::new(WafLiteConfig {
            rules: vec![WafRule::SqlInjection],
            mode: WafMode::Block,
            reject_status: 403,
            inspect_body: true,
            body_limit: 1024,
        })
        .unwrap();

        let mut ctx = GatewayCtx::default();
        ctx.set_state(WafBodyState {
            collector: BodyBufferCollector::new(1024),
        });

        // 构造两个分块的恶意请求：chunk1 = "user=admin' ", chunk2 = "OR 1=1 --"
        let mut chunk1 = Some(Bytes::from_static(b"user=admin' "));
        let act1 = plugin
            .process_body_chunk(&mut chunk1, false, &mut ctx)
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(chunk1.is_none(), "未结束时 chunk 必须被暂扣 (*body = None)");

        let mut chunk2 = Some(Bytes::from_static(b"OR 1=1 --"));
        let act2 = plugin
            .process_body_chunk(&mut chunk2, true, &mut ctx)
            .unwrap();

        match act2 {
            PluginAction::ShortCircuit { status, .. } => {
                assert_eq!(
                    status, 403,
                    "包含注入 payload 的完整请求体在 end_of_stream 时必须被短路拦截"
                );
            }
            _ => panic!("预期被短路拦截，实际得到: {:?}", act2),
        }

        // 测试正常分块请求完整放行
        let mut ctx_safe = GatewayCtx::default();
        ctx_safe.set_state(WafBodyState {
            collector: BodyBufferCollector::new(1024),
        });

        let mut safe_chunk1 = Some(Bytes::from_static(b"user=alice&"));
        let act1 = plugin
            .process_body_chunk(&mut safe_chunk1, false, &mut ctx_safe)
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(safe_chunk1.is_none(), "未结束时 chunk 必须被暂扣");

        let mut safe_chunk2 = Some(Bytes::from_static(b"action=login"));
        let act2 = plugin
            .process_body_chunk(&mut safe_chunk2, true, &mut ctx_safe)
            .unwrap();
        assert_eq!(act2, PluginAction::Continue);
        assert_eq!(
            safe_chunk2,
            Some(Bytes::from_static(b"user=alice&action=login")),
            "安全请求在 end_of_stream 时必须将拼接后的完整请求体放行发往上游"
        );

        // 测试超限拦截防 DoS
        let mut ctx_overflow = GatewayCtx::default();
        ctx_overflow.set_state(WafBodyState {
            collector: BodyBufferCollector::new(10), // 上限 10 字节
        });
        let mut big_chunk = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = plugin
            .process_body_chunk(&mut big_chunk, false, &mut ctx_overflow)
            .unwrap();
        match act_overflow {
            PluginAction::ShortCircuit { status, .. } => {
                assert_eq!(status, 413, "超限请求必须返回 413 拦截");
            }
            _ => panic!("超限应当返回 ShortCircuit 413"),
        }
    }

    #[test]
    fn test_waf_log_redaction_and_three_round_decode() {
        assert_eq!(
            redact_header_for_log("Authorization", "Bearer secret-jwt-token"),
            "[REDACTED]"
        );
        assert_eq!(
            redact_header_for_log("Cookie", "session=abc; union select 1"),
            "[REDACTED]"
        );
        assert_eq!(
            redact_header_for_log("X-Api-Key", "my-secret-key"),
            "[REDACTED]"
        );
        let long_ua = "a".repeat(200);
        let redacted_ua = redact_header_for_log("User-Agent", &long_ua);
        assert!(redacted_ua.ends_with("...(truncated)"));
        assert!(redacted_ua.len() < 160);

        let plugin = WafLitePlugin::new(WafLiteConfig {
            mode: WafMode::Block,
            rules: default_all_rules(),
            reject_status: 403,
            inspect_body: false,
            body_limit: 1024,
        })
        .unwrap();
        // 双重 URL 编码的 XSS 载荷 (<script> -> %3Cscript%3E -> %253Cscript%253E) 在 3 轮内应命中
        assert_eq!(
            plugin.inspect_normalized("%253Cscript%253Ealert(1)%253C/script%253E"),
            Some(WafRule::Xss)
        );
    }
}
