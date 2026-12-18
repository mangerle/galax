pub mod matchers;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PeerCandidates, PluginAction, PluginPhases,
};
use galax_model::ServiceInstance;
use matchers::{CompiledRoutingRule, ParsedRequestContext, matches_with_ctx};
use pingora::proxy::Session;
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

pub use galax_plugin_schema::traffic_routing::*;

/// 运行时流量路由上下文状态：共享标签字符串，避免规则命中路径重复克隆。
#[derive(Debug, Clone)]
pub(crate) struct TrafficRoutingState {
    pub(crate) active_tag: Arc<str>,
}

/// 统一全链路流量路由与染色插件（TrafficRouting）。
pub struct TrafficRoutingPlugin {
    meta_key: String,
    rules: Vec<CompiledRoutingRule>,
    default_tag: Option<Arc<str>>,
    empty_tag: Arc<str>,
    fallback_chains: HashMap<String, Vec<String>>,
    default_fallback_chain: Vec<String>,
    inject_headers: bool,
    routing_headers: Vec<http::header::HeaderName>,
    primary_inject_header: http::header::HeaderName,
    baggage_header: http::header::HeaderName,
    auto_fallback: bool,
}

impl TrafficRoutingPlugin {
    /// 构建统一流量路由插件实例并校验配置字段合法性。
    ///
    /// # Errors
    /// 当 `meta_key` 为空或 `routing_headers` 包含非法 HTTP Header 名称时返回错误。
    pub fn new(mut config: TrafficRoutingConfig) -> anyhow::Result<Self> {
        let parsed_headers = validate_and_parse_headers(&config)?;
        let primary_inject_header = parsed_headers
            .iter()
            .find(|h| h.as_str() != "baggage")
            .cloned()
            .unwrap_or_else(|| http::header::HeaderName::from_static("x-traffic-lane"));

        config.rules.sort_by_key(|r| r.order);
        let mut compiled_rules = Vec::with_capacity(config.rules.len());
        for rule in config.rules {
            compiled_rules.push(CompiledRoutingRule::compile(rule)?);
        }

        Ok(Self {
            meta_key: config.meta_key,
            rules: compiled_rules,
            default_tag: config.default_tag.map(Arc::from),
            empty_tag: Arc::from(""),
            fallback_chains: config.fallback_chains,
            default_fallback_chain: config.default_fallback_chain,
            inject_headers: config.inject_headers,
            routing_headers: parsed_headers,
            primary_inject_header,
            baggage_header: http::header::HeaderName::from_static("baggage"),
            auto_fallback: config.auto_fallback,
        })
    }

    /// 从上游或外部请求头中提取已存在的流量路由标签（借用请求头切片，避免提前分配）。
    fn extract_incoming_tag<'a>(&self, session: &'a Session) -> Option<&'a str> {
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
                                return Some(v_trimmed);
                            }
                        }
                    }
                } else {
                    return Some(trimmed);
                }
            }
        }
        None
    }

    /// 判定当前请求的最终目标流量标签：规则与默认标签直接共享预编译字符串，仅在请求头携带标签时分配一次。
    fn determine_tag(&self, session: &Session) -> Arc<str> {
        if let Some(existing) = self.extract_incoming_tag(session) {
            return Arc::from(existing);
        }
        let header = session.req_header();
        let mut parsed = ParsedRequestContext::new(header);
        for rule in &self.rules {
            if matches_with_ctx(rule, &mut parsed) {
                return Arc::clone(&rule.target_tag);
            }
        }
        match &self.default_tag {
            Some(tag) => Arc::clone(tag),
            None => Arc::clone(&self.empty_tag),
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

        let baggage_name = self.baggage_header.clone();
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
            let mut out = String::with_capacity(5 + active_tag.len());
            out.push_str("lane=");
            out.push_str(active_tag);
            out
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
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::UPSTREAM_PEER_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let determined_tag = self.determine_tag(session);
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
            .map(|s| s.active_tag.as_ref())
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(TrafficRoutingPlugin::new(config).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(
    TrafficRoutingPlugin,
    galax_plugin_schema::traffic_routing::META
);

#[cfg(test)]
mod tests;
