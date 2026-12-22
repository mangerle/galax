//! Waf 插件：上下文感知解码归一化、纯 Rust SQLi/XSS 词法引擎、规则治理与 Redis 动态封禁。

mod ban;
mod inputs;
mod protocol;
mod rules;
mod sql_lexer;
mod transform;
mod xss_lexer;

use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::Arc;

use bytes::Bytes;
use pingora::proxy::Session;

use crate::context::PluginCtx;
use crate::impls::body_pipeline::{
    SharedBodyChunkOutcome, drive_shared_body_chunk, hint_request_body_capacity,
};
use crate::impls::client_ip::resolve_client_ip;
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

pub use galax_plugin_schema::waf::*;

use ban::{AutoBan, BanLookup};
use inputs::{BodyScanKind, scan_body, scan_request_head, select_body_kind};
use rules::{CompiledWaf, WafMatch};

/// 请求体超过该阈值时把变换与检测卸载到 `spawn_blocking`，避免阻塞 Tokio Worker。
const WAF_BODY_OFFLOAD_THRESHOLD: usize = 1024;
/// 日志中字段名与规则标识的最大展示字节数，防止日志注入与日志膨胀。
const MAX_LOG_FIELD_BYTES: usize = 64;

/// 请求级 WAF 状态：跨请求头与请求体阶段累计异常评分与已命中规则。
pub(crate) struct WafRequestState {
    body_kind: BodyScanKind,
    client_ip: Option<IpAddr>,
    seen_rule_ids: Vec<String>,
    score: u32,
}

impl WafRequestState {
    fn new(body_kind: BodyScanKind, client_ip: Option<IpAddr>) -> Self {
        Self {
            body_kind,
            client_ip,
            seen_rule_ids: Vec::with_capacity(4),
            score: 0,
        }
    }

    /// 合并去重后的命中：同一规则在同一请求内只计分一次，防止多视图/多字段重复抬分。
    fn add_matches(&mut self, matches: Vec<WafMatch>) -> (u32, Vec<WafMatch>) {
        let mut added_score = 0u32;
        let mut added = Vec::with_capacity(matches.len());
        for matched in matches {
            if self
                .seen_rule_ids
                .iter()
                .any(|rule_id| rule_id == matched.rule_id.as_ref())
            {
                continue;
            }
            self.seen_rule_ids.push(matched.rule_id.to_string());
            self.score = self.score.saturating_add(matched.score);
            added_score = added_score.saturating_add(matched.score);
            added.push(matched);
        }
        (added_score, added)
    }
}

struct BodyScanOutput {
    bytes: Bytes,
    matches: Vec<WafMatch>,
}

/// Waf 插件：统一承载检测引擎、例外白名单、异常评分与动态封禁。
pub struct WafPlugin {
    compiled: Arc<CompiledWaf>,
    mode: WafMode,
    reject_status: u16,
    inspect_body: bool,
    body_limit: usize,
    body_budget: BodyMemoryBudget,
    auto_ban: Option<AutoBan>,
}

impl WafPlugin {
    /// 使用默认构建上下文构造 Waf 插件（适用于无外部 Redis 依赖的纯配置场景）。
    ///
    /// # Errors
    /// 配置校验失败、正则编译失败或配置 `auto_ban` 但未注入 Redis 时返回中文错误。
    pub fn new(config: WafConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    /// 使用网关构建上下文构造 Waf 插件，注入请求体内存预算与可选 Redis 句柄。
    ///
    /// # Errors
    /// 配置校验失败、规则编译失败或 `auto_ban` 缺少 Redis 连接池时返回中文错误。
    pub fn with_context(config: WafConfig, context: &PluginBuildContext) -> anyhow::Result<Self> {
        validate_waf_config(&config)?;
        let compiled = Arc::new(CompiledWaf::compile(&config)?);
        let auto_ban = match &config.auto_ban {
            Some(auto_ban_config) => Some(AutoBan::new(auto_ban_config, context.redis())?),
            None => None,
        };
        Ok(Self {
            compiled,
            mode: config.mode,
            reject_status: config.reject_status,
            inspect_body: config.inspect_body,
            body_limit: config.body_limit,
            body_budget: context.body_budget(),
            auto_ban,
        })
    }

    fn evaluate_reject(&self, score: u32) -> Option<PluginAction> {
        if self.mode == WafMode::Block && score >= self.compiled.threshold() {
            Some(PluginAction::reject(
                self.reject_status,
                "WAF_BLOCKED",
                "请求被 Web 防火墙拦截",
            ))
        } else {
            None
        }
    }

    fn reject_banned(&self) -> PluginAction {
        PluginAction::reject(
            self.reject_status,
            "WAF_BANNED",
            "客户端 IP 因高频攻击被临时封禁",
        )
    }

    fn resolve_ban_ip(&self, session: &Session, ctx: &PluginCtx) -> Option<IpAddr> {
        let auto_ban = self.auto_ban.as_ref()?;
        resolve_client_ip(
            session,
            ctx,
            auto_ban.trust_x_forwarded_for(),
            auto_ban.trusted_proxies(),
        )
    }

    fn report_attack(&self, client_ip: Option<IpAddr>, score: u32) {
        if score == 0 {
            return;
        }
        if let (Some(auto_ban), Some(ip)) = (&self.auto_ban, client_ip) {
            auto_ban.report_attack(ip, score);
        }
    }

    fn log_matches(&self, phase: &'static str, total_score: u32, matches: &[WafMatch]) {
        if matches.is_empty() {
            return;
        }
        let mut details = String::with_capacity(matches.len().saturating_mul(64));
        for (index, matched) in matches.iter().enumerate() {
            if index > 0 {
                details.push_str("; ");
            }
            let _ = write!(
                details,
                "{}[score={}, severity={}, target={}",
                sanitize_log_text(&matched.rule_id, MAX_LOG_FIELD_BYTES),
                matched.score,
                matched.severity.as_str(),
                matched.target.as_str()
            );
            if let Some(field_name) = &matched.field_name {
                let _ = write!(
                    details,
                    ", field={}",
                    sanitize_log_text(field_name, MAX_LOG_FIELD_BYTES)
                );
            }
            if !matched.message.is_empty() {
                let _ = write!(
                    details,
                    ", message={}",
                    sanitize_log_text(&matched.message, MAX_LOG_FIELD_BYTES)
                );
            }
            if !matched.tags.is_empty() {
                details.push_str(", tags=");
                for (tag_index, tag) in matched.tags.iter().enumerate() {
                    if tag_index > 0 {
                        details.push(',');
                    }
                    details.push_str(&sanitize_log_text(tag, MAX_LOG_FIELD_BYTES));
                }
            }
            details.push(']');
        }
        log::warn!(
            "Waf 命中规则 [phase={}, mode={:?}, score={}/{}]: {}",
            phase,
            self.mode,
            total_score,
            self.compiled.threshold(),
            details
        );
    }

    fn finish_body_scan(
        &self,
        outcome: BodyScanOutput,
        ctx: &mut PluginCtx,
        body: &mut Option<Bytes>,
    ) -> PluginAction {
        let Some(state) = ctx.get_state_mut::<WafRequestState>() else {
            *body = Some(outcome.bytes);
            return PluginAction::Continue;
        };
        let (added_score, added_matches) = state.add_matches(outcome.matches);
        let total_score = state.score;
        let client_ip = state.client_ip;
        if !added_matches.is_empty() {
            self.log_matches("body", total_score, &added_matches);
            self.report_attack(client_ip, added_score);
        }
        if let Some(action) = self.evaluate_reject(total_score) {
            return action;
        }
        *body = Some(outcome.bytes);
        PluginAction::Continue
    }

    fn request_head_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let (body_kind, content_length_hint) = {
            let request = session.req_header();
            let content_type = request
                .headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let hint = if self.inspect_body {
                crate::parse_content_length(&request.headers)
            } else {
                None
            };
            (select_body_kind(content_type), hint)
        };
        if let Some(hint) = content_length_hint {
            hint_request_body_capacity(ctx, hint);
        }

        let client_ip = self.resolve_ban_ip(session, ctx);
        if let (Some(auto_ban), Some(ip)) = (&self.auto_ban, client_ip)
            && auto_ban.lookup_local(ip) == BanLookup::Banned
        {
            log::debug!("Waf 本地封禁缓存命中，直接拒绝请求 [ip={ip}]");
            return HookOutput::Ready(Ok(self.reject_banned()));
        }

        let scanned = scan_request_head(&self.compiled, session);
        let mut state = WafRequestState::new(body_kind, client_ip);
        let (added_score, added_matches) = state.add_matches(scanned);
        if !added_matches.is_empty() {
            self.log_matches("request", state.score, &added_matches);
            self.report_attack(client_ip, added_score);
        }
        if let Some(action) = self.evaluate_reject(state.score) {
            return HookOutput::Ready(Ok(action));
        }
        if self.inspect_body {
            ctx.set_state(state);
        }

        if let (Some(auto_ban), Some(ip)) = (&self.auto_ban, client_ip) {
            match auto_ban.lookup_local(ip) {
                BanLookup::Banned => return HookOutput::Ready(Ok(self.reject_banned())),
                BanLookup::Allowed => return HookOutput::Ready(Ok(PluginAction::Continue)),
                BanLookup::Unknown => {
                    return HookOutput::Pending(Box::pin(async move {
                        if auto_ban.is_banned_remote(ip).await {
                            Ok(self.reject_banned())
                        } else {
                            Ok(PluginAction::Continue)
                        }
                    }));
                }
            }
        }
        HookOutput::Ready(Ok(PluginAction::Continue))
    }
}

impl GatewayPlugin for WafPlugin {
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
        self.request_head_filter(session, ctx)
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let Some(body_kind) = ctx
            .get_state::<WafRequestState>()
            .map(|state| state.body_kind)
        else {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        };
        let full_bytes = match drive_shared_body_chunk(
            "Waf",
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

        if full_bytes.len() > WAF_BODY_OFFLOAD_THRESHOLD {
            let compiled = Arc::clone(&self.compiled);
            let scan_bytes = full_bytes.clone();
            return HookOutput::Pending(Box::pin(async move {
                let matches = tokio::task::spawn_blocking(move || {
                    scan_body(&compiled, &scan_bytes, body_kind)
                })
                .await
                .map_err(|error| {
                    crate::PluginError::execution("Waf", "等待 WAF 请求体检测任务", error)
                })?;
                Ok(self.finish_body_scan(
                    BodyScanOutput {
                        bytes: full_bytes,
                        matches,
                    },
                    ctx,
                    body,
                ))
            }));
        }
        let matches = scan_body(&self.compiled, &full_bytes, body_kind);
        HookOutput::Ready(Ok(self.finish_body_scan(
            BodyScanOutput {
                bytes: full_bytes,
                matches,
            },
            ctx,
            body,
        )))
    }
}

impl GatewayPluginWithConfig for WafPlugin {
    type Config = WafConfig;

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

crate::register_plugin!(WafPlugin, galax_plugin_schema::waf::META);

fn sanitize_log_text(value: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(value.len().min(max_bytes));
    for ch in value.chars() {
        if out.len() >= max_bytes {
            break;
        }
        if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod crs_tests;
#[cfg(test)]
mod tests;
