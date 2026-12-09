use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use galax_common::ServiceInstance;
use galax_common::predicates::HeaderMatch;
use pingora::proxy::Session;
use rand::Rng;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

fn default_meta_key() -> String {
    "lane".to_string()
}

fn default_lane_headers() -> Vec<String> {
    vec!["x-traffic-lane".to_string(), "baggage".to_string()]
}

/// 单条流量泳道染色匹配规则
#[derive(Debug, Clone, Deserialize)]
pub struct LaneRule {
    /// 规则名称
    #[serde(default)]
    pub name: String,
    /// 目标泳道标识，例如 "dev-feature-a" 或 "gray"
    pub target_lane: String,
    /// 规则优先级，数值越小越优先匹配
    #[serde(default)]
    pub order: i32,
    /// 请求头匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub headers: HashMap<String, HeaderMatch>,
    /// URL 查询参数匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub query: HashMap<String, HeaderMatch>,
    /// Cookie 匹配规则（多项为 AND 关系）
    #[serde(default)]
    pub cookies: HashMap<String, HeaderMatch>,
    /// 流量百分比切分 (1~100)
    #[serde(default)]
    pub percentage: Option<u8>,
}

impl LaneRule {
    /// 评估请求是否命中此染色规则（独立调用入口，兼容单测）
    pub fn matches(&self, session: &Session) -> bool {
        let mut parsed = ParsedRequestContext::new();
        self.matches_with_ctx(session, &mut parsed)
    }

    /// 评估请求是否命中此染色规则，复用单请求级 Query/Cookie 懒解析缓存
    fn matches_with_ctx(&self, session: &Session, parsed: &mut ParsedRequestContext) -> bool {
        let req_header = session.req_header();

        // 1. 请求头匹配
        for (header_name, matcher) in &self.headers {
            let matched = req_header
                .headers
                .get(header_name.as_str())
                .and_then(|v| v.to_str().ok())
                .map(|val| matcher.matches(val))
                .unwrap_or(false);
            if !matched {
                return false;
            }
        }

        // 2. Query 参数匹配（使用请求级缓存）
        if !self.query.is_empty() {
            let query_map = parsed.query_map(req_header);
            for (query_key, matcher) in &self.query {
                let matched = query_map
                    .get(query_key)
                    .map(|val| matcher.matches(val))
                    .unwrap_or(false);
                if !matched {
                    return false;
                }
            }
        }

        // 3. Cookie 匹配（使用请求级缓存，兼容 HTTP/2 多 Cookie 头）
        if !self.cookies.is_empty() {
            let cookie_map = parsed.cookie_map(req_header);
            for (cookie_key, matcher) in &self.cookies {
                let matched = cookie_map
                    .get(cookie_key)
                    .map(|val| matcher.matches(val))
                    .unwrap_or(false);
                if !matched {
                    return false;
                }
            }
        }

        // 4. 百分比切分 (0~100)
        if let Some(pct) = self.percentage {
            if pct == 0 {
                return false;
            }
            if pct < 100 {
                let mut rng = rand::thread_rng();
                let roll: u8 = rng.gen_range(1..=100);
                if roll > pct {
                    return false;
                }
            }
        }

        true
    }
}

/// 单请求内跨规则共享的 Query 与 Cookie 懒解析缓存，避免 N 条规则重复解析。
struct ParsedRequestContext {
    query: Option<HashMap<String, String>>,
    cookies: Option<HashMap<String, String>>,
}

impl ParsedRequestContext {
    fn new() -> Self {
        Self {
            query: None,
            cookies: None,
        }
    }

    fn query_map(&mut self, header: &http::request::Parts) -> &HashMap<String, String> {
        self.query.get_or_insert_with(|| {
            header
                .uri
                .query()
                .map(|q| {
                    url::form_urlencoded::parse(q.as_bytes())
                        .into_owned()
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn cookie_map(&mut self, header: &http::request::Parts) -> &HashMap<String, String> {
        self.cookies.get_or_insert_with(|| parse_cookies(header))
    }
}

/// 解析请求中的所有 Cookie 头（使用 get_all 兼容 HTTP/2 多 Cookie 头拆分）
fn parse_cookies(header: &http::request::Parts) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for val in header.headers.get_all(http::header::COOKIE) {
        if let Ok(cookie_str) = val.to_str() {
            for pair in cookie_str.split(';') {
                let trimmed = pair.trim();
                if let Some((k, v)) = trimmed.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
    }
    map
}

/// 全链路流量泳道插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficLaneConfig {
    /// 上游物理实例 metadata 中对应的泳道标识 Key（默认 "lane"）
    #[serde(default = "default_meta_key")]
    pub meta_key: String,

    /// 泳道染色规则列表（按 order 升序评估）
    #[serde(default)]
    pub rules: Vec<LaneRule>,

    /// 未匹配任何规则时的默认泳道（为空表示进入基线无标签节点）
    #[serde(default)]
    pub default_lane: Option<String>,

    /// 级联回退泳道映射：针对特定泳道指定回退链
    /// 例如: { "dev-feature-a": ["staging", "baseline"] }
    #[serde(default)]
    pub fallback_chains: HashMap<String, Vec<String>>,

    /// 全局默认级联回退链（若泳道在 fallback_chains 中未单独配置）
    #[serde(default)]
    pub default_fallback_chain: Vec<String>,

    /// 是否自动向请求头注入 W3C Baggage 与自定义染色头（默认 true）
    #[serde(default = "crate::impls::default_true")]
    pub inject_headers: bool,

    /// 透传用的请求头名称列表（默认包含 "x-traffic-lane", "baggage"）
    #[serde(default = "default_lane_headers")]
    pub lane_headers: Vec<String>,

    /// 当全级联链均无可用节点时，是否自动回退全量健康实例（默认 true，false 时拒绝请求 503）
    #[serde(default = "crate::impls::default_true")]
    pub auto_fallback: bool,
}

/// 运行时泳道上下文状态
#[derive(Debug, Clone)]
struct TrafficLaneState {
    active_lane: String,
}

/// 全链路流量泳道插件（Traffic Lane）
pub struct TrafficLanePlugin {
    meta_key: String,
    rules: Vec<LaneRule>,
    default_lane: Option<String>,
    fallback_chains: HashMap<String, Vec<String>>,
    default_fallback_chain: Vec<String>,
    inject_headers: bool,
    lane_headers: Vec<String>,
    auto_fallback: bool,
}

impl TrafficLanePlugin {
    pub fn new(mut config: TrafficLaneConfig) -> anyhow::Result<Self> {
        // 按 order 升序排序规则
        config.rules.sort_by_key(|r| r.order);

        Ok(Self {
            meta_key: config.meta_key,
            rules: config.rules,
            default_lane: config.default_lane,
            fallback_chains: config.fallback_chains,
            default_fallback_chain: config.default_fallback_chain,
            inject_headers: config.inject_headers,
            lane_headers: config.lane_headers,
            auto_fallback: config.auto_fallback,
        })
    }

    /// 从上游或外部请求头中提取已有泳道标识
    fn extract_incoming_lane(&self, session: &Session) -> Option<String> {
        let headers = &session.req_header().headers;

        // 1. 尝试从自定义 lane_headers 中提取
        for h in &self.lane_headers {
            if let Some(val) = headers.get(h.as_str()).and_then(|v| v.to_str().ok()) {
                if !val.trim().is_empty() {
                    // 若为 baggage 格式，解析 lane=<val>
                    if h.eq_ignore_ascii_case("baggage") {
                        for item in val.split(',') {
                            if let Some((k, v)) = item.trim().split_once('=') {
                                if k.trim() == "lane" {
                                    return Some(v.trim().to_string());
                                }
                            }
                        }
                    } else {
                        return Some(val.trim().to_string());
                    }
                }
            }
        }
        None
    }
}
impl GatewayPlugin for TrafficLanePlugin {
    fn name(&self) -> &str {
        "TrafficLane"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::UPSTREAM_PEER_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            // 1. 判定目标泳道
            let determined_lane = if let Some(existing) = self.extract_incoming_lane(session) {
                existing
            } else {
                // 评估规则链（单次懒解析 Query/Cookie 供全规则复用）
                let mut matched_lane = None;
                let mut parsed = ParsedRequestContext::new();
                for rule in &self.rules {
                    if rule.matches_with_ctx(session, &mut parsed) {
                        matched_lane = Some(rule.target_lane.clone());
                        break;
                    }
                }
                matched_lane
                    .or_else(|| self.default_lane.clone())
                    .unwrap_or_default()
            };

            // 2. 注入请求头与透传信息
            if self.inject_headers && !determined_lane.is_empty() {
                let req_header = session.req_header_mut();

                // 注入自定义泳道头 (如 x-traffic-lane)，必须走 insert_header 同步 Pingora CaseMap
                if let Ok(h_val) = http::HeaderValue::from_str(&determined_lane)
                    && let Err(e) = req_header.insert_header("x-traffic-lane", h_val)
                {
                    log::warn!("TrafficLane 插件: 注入 x-traffic-lane 请求头失败: {:?}", e);
                }

                // 注入 W3C Baggage 标准头: baggage: lane=xxx (若已有 baggage 则先剔除旧 lane= 键，防止重复)
                let new_baggage_item = format!("lane={}", determined_lane);
                let combined_baggage = if let Some(old_val) = req_header
                    .headers
                    .get(http::header::HeaderName::from_static("baggage"))
                    .and_then(|v| v.to_str().ok())
                {
                    let mut kept_items: Vec<&str> = old_val
                        .split(',')
                        .map(|s| s.trim())
                        .filter(|item| {
                            if let Some((k, _)) = item.split_once('=') {
                                k.trim() != "lane"
                            } else {
                                true
                            }
                        })
                        .collect();
                    kept_items.push(&new_baggage_item);
                    kept_items.join(",")
                } else {
                    new_baggage_item
                };

                if let Ok(bag_val) = http::HeaderValue::from_str(&combined_baggage)
                    && let Err(e) = req_header.insert_header("baggage", bag_val)
                {
                    log::warn!("TrafficLane 插件: 注入 baggage 请求头失败: {:?}", e);
                }
            }

            // 保存泳道状态
            ctx.set_state(TrafficLaneState {
                active_lane: determined_lane,
            });

            Ok(PluginAction::Continue)
        })
    }

    fn upstream_peer_filter(
        &self,
        _session: &mut Session,
        instances: &mut Vec<Arc<ServiceInstance>>,
        ctx: &mut PluginCtx,
    ) -> anyhow::Result<()> {
        let active_lane = ctx
            .get_state::<TrafficLaneState>()
            .map(|s| s.active_lane.clone())
            .unwrap_or_default();

        // 构造级联候选链：[active_lane, ...fallback_chain, "baseline"]
        let mut candidates = Vec::new();
        if !active_lane.is_empty() && active_lane != "baseline" {
            candidates.push(active_lane.clone());
            if let Some(chain) = self.fallback_chains.get(&active_lane) {
                for c in chain {
                    if !candidates.contains(c) {
                        candidates.push(c.clone());
                    }
                }
            } else {
                for c in &self.default_fallback_chain {
                    if !candidates.contains(c) {
                        candidates.push(c.clone());
                    }
                }
            }
        }

        // 基线作为降级兜底候选
        if !candidates.contains(&"baseline".to_string()) {
            candidates.push("baseline".to_string());
        }

        // 依次在候选链中寻找匹配的实例层级
        let mut matched_candidate = None;
        for cand in &candidates {
            let is_baseline = cand == "baseline" || cand.is_empty();
            let count = instances
                .iter()
                .filter(|inst| match inst.metadata.get(&self.meta_key) {
                    Some(v) => {
                        if is_baseline {
                            v.trim().is_empty()
                        } else {
                            v == cand
                        }
                    }
                    None => is_baseline,
                })
                .count();

            if count > 0 {
                matched_candidate = Some(cand.clone());
                break;
            }
        }

        if let Some(target) = matched_candidate {
            let is_baseline = target == "baseline" || target.is_empty();
            instances.retain(|inst| match inst.metadata.get(&self.meta_key) {
                Some(v) => {
                    if is_baseline {
                        v.trim().is_empty()
                    } else {
                        v == &target
                    }
                }
                None => is_baseline,
            });
            log::debug!(
                "TrafficLane: 命中泳道节点层级 [{}], 保留实例数: {}",
                target,
                instances.len()
            );
        } else if self.auto_fallback {
            log::warn!(
                "TrafficLane: 候选链 {:?} 均无匹配节点, 自动降级回退到全量健康实例 (数量: {})",
                candidates,
                instances.len()
            );
        } else {
            log::warn!(
                "TrafficLane: 候选链 {:?} 均无匹配节点且禁用自动降级, 请求拒绝",
                candidates
            );
            instances.clear();
        }

        Ok(())
    }

    fn has_upstream_peer_filter(&self) -> bool {
        true
    }
}

impl GatewayPluginWithConfig for TrafficLanePlugin {
    type Config = TrafficLaneConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(TrafficLanePlugin::new(config)?))
    }
}

crate::register_plugin!(TrafficLanePlugin, "TrafficLane");

#[cfg(test)]
mod tests;
