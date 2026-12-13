pub mod matchers;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PeerCandidates, PluginAction, PluginPhases,
};
use galax_model::ServiceInstance;
use matchers::{ParsedRequestContext, RoutingRule};
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write;
use std::str::FromStr;
use std::sync::Arc;

fn default_meta_key() -> String {
    "lane".to_string()
}

pub(crate) fn default_routing_headers() -> Vec<String> {
    vec![
        "x-traffic-lane".to_string(),
        "x-traffic-color".to_string(),
        "x-gray-version".to_string(),
        "baggage".to_string(),
    ]
}

/// 统一全链路流量路由与染色插件配置（整合灰度、染色与泳道隔离）。
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficRoutingConfig {
    /// 上游物理实例 metadata 中对应的流量标签 Key（默认 "lane"）
    #[serde(default = "default_meta_key")]
    pub meta_key: String,

    /// 流量染色与路由规则列表（按 order 升序评估）
    #[serde(default)]
    pub rules: Vec<RoutingRule>,

    /// 未匹配任何规则时的默认流量标签（为空表示进入基线无标签节点）
    #[serde(default, alias = "default_lane")]
    pub default_tag: Option<String>,

    /// 级联回退链映射：针对特定标签指定降级顺序，例如 { "dev-a": ["staging", "baseline"] }
    #[serde(default)]
    pub fallback_chains: HashMap<String, Vec<String>>,

    /// 全局默认级联回退链（若当前标签在 fallback_chains 中未单独配置）
    #[serde(default)]
    pub default_fallback_chain: Vec<String>,

    /// 是否自动向请求头注入透传染色头与 W3C Baggage（默认 true）
    #[serde(default = "crate::impls::default_true")]
    pub inject_headers: bool,

    /// 提取与透传用的请求头名称列表
    #[serde(default = "default_routing_headers", alias = "lane_headers")]
    pub routing_headers: Vec<String>,

    /// 当级联回退链均无可用节点时，是否自动回退全量健康实例（默认 true，false 时返回 503）
    #[serde(default = "crate::impls::default_true")]
    pub auto_fallback: bool,
}

/// 运行时流量路由上下文状态。
#[derive(Debug, Clone)]
pub(crate) struct TrafficRoutingState {
    pub(crate) active_tag: String,
}

/// 统一全链路流量路由与染色插件（TrafficRouting）。
pub struct TrafficRoutingPlugin {
    meta_key: String,
    rules: Vec<RoutingRule>,
    default_tag: Option<String>,
    fallback_chains: HashMap<String, Vec<String>>,
    default_fallback_chain: Vec<String>,
    inject_headers: bool,
    routing_headers: Vec<http::header::HeaderName>,
    primary_inject_header: http::header::HeaderName,
    auto_fallback: bool,
}

impl TrafficRoutingPlugin {
    /// 校验与解析全链路流量路由配置中的 Header 列表（供构建与预检共用）。
    fn validate_and_parse_headers(
        config: &TrafficRoutingConfig,
    ) -> anyhow::Result<Vec<http::header::HeaderName>> {
        if config.meta_key.trim().is_empty() {
            anyhow::bail!("TrafficRouting: meta_key 不能为空");
        }
        let mut parsed_headers = Vec::with_capacity(config.routing_headers.len());
        for raw in &config.routing_headers {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!("TrafficRouting: routing_headers 不能包含空名称");
            }
            parsed_headers.push(http::header::HeaderName::from_str(trimmed)?);
        }
        Ok(parsed_headers)
    }

    /// 构建统一流量路由插件实例并校验配置字段合法性。
    ///
    /// # Errors
    /// 当 `meta_key` 为空或 `routing_headers` 包含非法 HTTP Header 名称时返回错误。
    pub fn new(mut config: TrafficRoutingConfig) -> anyhow::Result<Self> {
        let parsed_headers = Self::validate_and_parse_headers(&config)?;
        let primary_inject_header = parsed_headers
            .iter()
            .find(|h| h.as_str() != "baggage")
            .cloned()
            .unwrap_or_else(|| http::header::HeaderName::from_static("x-traffic-lane"));

        config.rules.sort_by_key(|r| r.order);

        Ok(Self {
            meta_key: config.meta_key,
            rules: config.rules,
            default_tag: config.default_tag,
            fallback_chains: config.fallback_chains,
            default_fallback_chain: config.default_fallback_chain,
            inject_headers: config.inject_headers,
            routing_headers: parsed_headers,
            primary_inject_header,
            auto_fallback: config.auto_fallback,
        })
    }

    /// 从上游或外部请求头中提取已存在的流量路由标签。
    fn extract_incoming_tag(&self, session: &Session) -> Option<String> {
        let headers = &session.req_header().headers;
        for h in &self.routing_headers {
            if let Some(val) = headers.get(h).and_then(|v| v.to_str().ok()) {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if h.as_str() == "baggage" {
                    for item in trimmed.split(',') {
                        if let Some((k, v)) = item.trim().split_once('=')
                            && k.trim() == "lane"
                        {
                            let v_trimmed = v.trim();
                            if !v_trimmed.is_empty() {
                                return Some(v_trimmed.to_string());
                            }
                        }
                    }
                } else {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    }

    /// 判定当前请求的最终目标流量标签（尽量返回借用，减少头部无改写场景分配）。
    fn determine_tag(&self, session: &Session) -> Cow<'_, str> {
        if let Some(existing) = self.extract_incoming_tag(session) {
            return Cow::Owned(existing);
        }
        let mut parsed = ParsedRequestContext::new();
        for rule in &self.rules {
            if rule.matches_with_ctx(session, &mut parsed) {
                return Cow::Borrowed(rule.target_tag.as_str());
            }
        }
        match &self.default_tag {
            Some(tag) => Cow::Borrowed(tag.as_str()),
            None => Cow::Borrowed(""),
        }
    }

    /// 注入自定义透传头与 W3C Baggage 标准头。
    fn inject_propagation_headers(&self, session: &mut Session, active_tag: &str) {
        let req_header = session.req_header_mut();
        if let Ok(h_val) = http::HeaderValue::from_str(active_tag)
            && let Err(e) = req_header.insert_header(self.primary_inject_header.clone(), h_val)
        {
            log::warn!(
                "TrafficRouting 插件: 注入透传头 [{}] 失败: {:?}",
                self.primary_inject_header,
                e
            );
        }

        let baggage_name = http::header::HeaderName::from_static("baggage");
        let combined_baggage = if let Some(old_val) = req_header
            .headers
            .get(&baggage_name)
            .and_then(|v| v.to_str().ok())
        {
            let mut out = String::with_capacity(old_val.len() + active_tag.len() + 6);
            for item in old_val.split(',').map(str::trim).filter(|i| !i.is_empty()) {
                let is_lane = item
                    .split_once('=')
                    .is_some_and(|(k, _)| k.trim() == "lane");
                if !is_lane {
                    if !out.is_empty() {
                        out.push(',');
                    }
                    out.push_str(item);
                }
            }
            if !out.is_empty() {
                out.push(',');
            }
            let _ = write!(&mut out, "lane={active_tag}");
            out
        } else {
            format!("lane={active_tag}")
        };

        if let Ok(bag_val) = http::HeaderValue::from_str(&combined_baggage)
            && let Err(e) = req_header.insert_header(baggage_name, bag_val)
        {
            log::warn!("TrafficRouting 插件: 注入 baggage 请求头失败: {:?}", e);
        }
    }

    /// 根据当前生效标签构造级联降级候选链（借用切片，零 String 克隆）。
    fn build_candidates<'a>(&'a self, active_tag: &'a str) -> Vec<&'a str> {
        let mut candidates: Vec<&'a str> = Vec::with_capacity(4);
        if !active_tag.is_empty() && active_tag != "baseline" {
            candidates.push(active_tag);
            let chain = self
                .fallback_chains
                .get(active_tag)
                .unwrap_or(&self.default_fallback_chain);
            for c in chain {
                let s = c.as_str();
                if !candidates.contains(&s) {
                    candidates.push(s);
                }
            }
        }
        if !candidates.contains(&"baseline") {
            candidates.push("baseline");
        }
        candidates
    }
}

impl GatewayPlugin for TrafficRoutingPlugin {
    fn name(&self) -> &'static str {
        "TrafficRouting"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::UPSTREAM_PEER_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let determined_tag = self.determine_tag(session).into_owned();
        if self.inject_headers && !determined_tag.is_empty() {
            self.inject_propagation_headers(session, &determined_tag);
        }
        ctx.set_state(TrafficRoutingState {
            active_tag: determined_tag,
        });
        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    fn upstream_peer_filter(
        &self,
        _session: &mut Session,
        candidates: &mut PeerCandidates<'_>,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let active_tag = ctx
            .get_state::<TrafficRoutingState>()
            .map(|s| s.active_tag.as_str())
            .unwrap_or("");
        let candidates_chain = self.build_candidates(active_tag);

        let matched_candidate = candidates_chain.iter().copied().find(|cand| {
            let is_baseline = *cand == "baseline" || cand.is_empty();
            candidates
                .iter()
                .any(|inst| instance_matches_tag(inst, &self.meta_key, cand, is_baseline))
        });

        if let Some(target) = matched_candidate {
            let is_baseline = target == "baseline" || target.is_empty();
            candidates
                .retain(|inst| instance_matches_tag(inst, &self.meta_key, target, is_baseline));
            log::debug!(
                "TrafficRouting: 命中流量标签层级 [{}], 保留实例数: {}",
                target,
                candidates.len()
            );
        } else if self.auto_fallback {
            log::warn!(
                "TrafficRouting: 候选链 {:?} 均无匹配节点, 自动降级回退到全量健康实例 (数量: {})",
                candidates_chain,
                candidates.len()
            );
        } else {
            log::warn!(
                "TrafficRouting: 候选链 {:?} 均无匹配节点且禁用自动降级, 请求拒绝",
                candidates_chain
            );
            candidates.clear();
        }

        Ok(())
    }
}

fn instance_matches_tag(
    inst: &ServiceInstance,
    meta_key: &str,
    target: &str,
    is_baseline: bool,
) -> bool {
    match inst.metadata.get(meta_key) {
        Some(v) if is_baseline => v.trim().is_empty(),
        Some(v) => v == target,
        None => is_baseline,
    }
}

impl GatewayPluginWithConfig for TrafficRoutingPlugin {
    type Config = TrafficRoutingConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = Self::validate_and_parse_headers(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(TrafficRoutingPlugin::new(config)?))
    }
}

crate::register_plugin!(
    TrafficRoutingPlugin,
    "TrafficRouting",
    "全链路流量路由 (TrafficRouting)",
    "统一灰度发布、全链路流量染色与泳道隔离，支持多维规则匹配、W3C Baggage 透传与级联降级回退。",
    "traffic"
);

#[cfg(test)]
mod tests;
