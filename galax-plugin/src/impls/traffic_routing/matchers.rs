use galax_common::predicates::HeaderMatch;
use pingora::proxy::Session;
use rand::Rng;
use serde::Deserialize;
use std::collections::HashMap;

/// 单条流量路由与染色匹配规则。
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingRule {
    /// 规则名称
    #[serde(default)]
    pub name: String,
    /// 目标流量标签（例如 "gray"、"canary" 或 "dev-feature-a"）
    #[serde(alias = "target_lane")]
    pub target_tag: String,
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
    /// 流量百分比切分 (0~100)
    #[serde(default)]
    pub percentage: Option<u8>,
}

impl RoutingRule {
    /// 评估请求是否命中此流量路由规则（独立调用入口，兼容单测）。
    pub fn matches(&self, session: &Session) -> bool {
        let mut parsed = ParsedRequestContext::new();
        self.matches_with_ctx(session, &mut parsed)
    }

    /// 评估请求是否命中此流量路由规则，复用单请求级 Query/Cookie 懒解析缓存。
    pub(crate) fn matches_with_ctx(
        &self,
        session: &Session,
        parsed: &mut ParsedRequestContext,
    ) -> bool {
        let req_header = session.req_header();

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
pub(crate) struct ParsedRequestContext {
    query: Option<HashMap<String, String>>,
    cookies: Option<HashMap<String, String>>,
}

impl ParsedRequestContext {
    pub(crate) fn new() -> Self {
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

/// 解析请求中的所有 Cookie 头（使用 get_all 兼容 HTTP/2 多 Cookie 头拆分）。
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
