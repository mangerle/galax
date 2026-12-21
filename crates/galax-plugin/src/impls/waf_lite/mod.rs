use super::body_pipeline::{
    SharedBodyChunkOutcome, drive_shared_body_chunk, drive_shared_request_body,
    hint_request_body_capacity, run_with_offload,
};
use crate::context::PluginCtx;
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::Arc;

pub use galax_plugin_schema::waf_lite::*;

mod scanner;
use scanner::{CompiledWafRules, DecodeMode};

/// 拦截日志回显片段的最大字节长度，防止超长载荷打爆日志存储。
const MAX_LOG_SNIPPET_BYTES: usize = 128;
/// 请求体大于该阈值时将多轮解码与门控正则扫描卸载到 `spawn_blocking`，避免阻塞 Tokio Worker。
/// 下调至 1 KiB：含编码/转义的正则与多轮扫描 CPU 开销明显，避免中等请求体占据异步事件循环。
const WAF_BODY_OFFLOAD_THRESHOLD: usize = 1024;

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
    if crate::impls::is_sensitive_header(name) {
        Cow::Borrowed("[REDACTED]")
    } else {
        redact_for_log(value)
    }
}

/// 根据请求 `Content-Type` 选择最匹配的请求体规范化模式，避免对 JSON 与纯文本正文误用表单 `+` 解码。
fn select_body_decode_mode(content_type: &str) -> DecodeMode {
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if crate::is_json_media_type(content_type) {
        DecodeMode::JsonEscaped
    } else if media_type.is_empty()
        || media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded")
    {
        DecodeMode::FormEncoded
    } else {
        DecodeMode::PercentOnly
    }
}

/// 暂存在插件槽位状态中的 WAF 请求体状态与解码语义（仅 1 字节，按请求槽位隔离存储）
#[derive(Clone, Copy)]
pub(crate) struct WafBodyState(DecodeMode);

impl Default for WafBodyState {
    fn default() -> Self {
        Self(DecodeMode::FormEncoded)
    }
}

/// WafLite 插件：扫描常见 Web 攻击向量，拦截 SQL 注入、XSS、路径穿越等。
pub struct WafLitePlugin {
    compiled: Arc<CompiledWafRules>,
    mode: WafMode,
    reject_status: u16,
    inspect_body: bool,
    body_limit: usize,
    body_budget: BodyMemoryBudget,
}

impl WafLitePlugin {
    pub fn new(config: WafLiteConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    pub fn with_context(
        config: WafLiteConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        if !(200..=599).contains(&config.reject_status) {
            anyhow::bail!(
                "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
                config.reject_status
            );
        }

        if config.body_limit == 0 {
            anyhow::bail!("body_limit 不能为 0");
        }

        let compiled = CompiledWafRules::compile(&config.rules)?;

        Ok(Self {
            compiled: Arc::new(compiled),
            mode: config.mode,
            reject_status: config.reject_status,
            inspect_body: config.inspect_body,
            body_limit: config.body_limit,
            body_budget: context.body_budget(),
        })
    }

    fn inspect_normalized_with_mode(&self, text: &str, mode: DecodeMode) -> Option<WafRule> {
        self.compiled
            .inspect_normalized_bytes(text.as_bytes(), mode)
    }

    #[cfg(test)]
    fn inspect_text(&self, text: &str) -> Option<WafRule> {
        self.compiled.inspect_bytes(text.as_bytes())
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
        let Some(body_state) = ctx.get_state::<WafBodyState>().copied() else {
            return Ok(PluginAction::Continue);
        };

        let full_bytes = match drive_shared_request_body(
            ctx,
            self.body_limit,
            self.body_budget.clone(),
            body,
            end_of_stream,
        ) {
            crate::BodyCollectStep::Buffering => return Ok(PluginAction::Continue),
            crate::BodyCollectStep::ShortCircuit(action) => return Ok(action),
            crate::BodyCollectStep::Completed(bytes) => bytes,
        };
        if full_bytes.is_empty() {
            return Ok(PluginAction::Continue);
        }
        let hit_rule = self
            .compiled
            .inspect_normalized_bytes(&full_bytes, body_state.0);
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
        META.name
    }

    fn phases(&self) -> PluginPhases {
        if self.inspect_body {
            PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
        } else {
            PluginPhases::REQUEST_FILTER
        }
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

            // 3. 扫描请求头(直接按原始字节检测，避免非 UTF-8 Header 绕过检查，仅命中时按需脱敏日志)
            for (name, value) in req_header.headers.iter() {
                if let Some(rule) = self
                    .compiled
                    .inspect_normalized_bytes(value.as_bytes(), DecodeMode::PercentOnly)
                {
                    let val_lossy = String::from_utf8_lossy(value.as_bytes());
                    log::warn!(
                        "WafLite 触发规则 [{}] 于 Header [{}]: {}, mode={:?}",
                        rule.name(),
                        name,
                        redact_header_for_log(name.as_str(), &val_lossy),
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
            // Content-Type 完全由客户端控制，不得据此跳过请求体扫描：无论声明为
            // multipart、octet-stream 还是图片/音视频，均按实际字节内容执行 WAF 检查，
            // 具体缓冲上限由 body_limit 与全局 BodyMemoryBudget 统一约束。
            if self.inspect_body {
                let content_type = req_header
                    .headers
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if let Some(hint) = crate::parse_content_length(&req_header.headers) {
                    hint_request_body_capacity(ctx, hint);
                }
                ctx.set_state(WafBodyState(select_body_decode_mode(content_type)));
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
        let Some(body_state) = ctx.get_state::<WafBodyState>().copied() else {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        };
        let full_bytes = match drive_shared_body_chunk(
            "WafLite",
            self.body_limit,
            &self.body_budget,
            ctx,
            body,
            end_of_stream,
        ) {
            SharedBodyChunkOutcome::Buffering | SharedBodyChunkOutcome::Empty => {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            }
            SharedBodyChunkOutcome::ShortCircuit(action) => {
                return HookOutput::Ready(Ok(action));
            }
            SharedBodyChunkOutcome::Ready(bytes) => bytes,
        };

        let decode_mode = body_state.0;
        let offload = full_bytes.len() > WAF_BODY_OFFLOAD_THRESHOLD;
        let compiled = Arc::clone(&self.compiled);
        let mode = self.mode;
        let reject_status = self.reject_status;
        run_with_offload(
            "WafLite",
            "等待 WAF 请求体检测任务",
            offload,
            move || {
                let hit = compiled.inspect_normalized_bytes(&full_bytes, decode_mode);
                (full_bytes, hit)
            },
            move |(full_bytes, hit_rule)| {
                Self::apply_body_inspection_result(full_bytes, hit_rule, mode, reject_status, body)
            },
        )
    }
}

impl GatewayPluginWithConfig for WafLitePlugin {
    type Config = WafLiteConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::with_context(config, context).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(WafLitePlugin, galax_plugin_schema::waf_lite::META);

#[cfg(test)]
mod tests;
