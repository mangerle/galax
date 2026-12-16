pub use galax_plugin_schema::traffic_routing::RoutingRule;
use pingora::proxy::Session;
use rand::random_range;
use std::collections::HashMap;

/// 流量路由规则运行时匹配扩展（配置结构体位于 schema crate，匹配逻辑保留在插件侧）。
pub trait RoutingRuleMatcher {
    /// 评估请求是否命中此流量路由规则（独立调用入口，兼容单测）。
    fn matches(&self, session: &Session) -> bool;
}

impl RoutingRuleMatcher for RoutingRule {
    fn matches(&self, session: &Session) -> bool {
        let mut parsed = ParsedRequestContext::new();
        matches_with_ctx(self, session, &mut parsed)
    }
}

/// 评估请求是否命中此流量路由规则，复用单请求级 Query/Cookie 懒解析缓存。
pub(crate) fn matches_with_ctx(
    rule: &RoutingRule,
    session: &Session,
    parsed: &mut ParsedRequestContext,
) -> bool {
    let req_header = session.req_header();

    for (header_name, matcher) in &rule.headers {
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

    if !rule.query.is_empty() {
        let query_map = parsed.query_map(req_header);
        for (query_key, matcher) in &rule.query {
            let matched = query_map
                .get(query_key)
                .map(|val| matcher.matches(val))
                .unwrap_or(false);
            if !matched {
                return false;
            }
        }
    }

    if !rule.cookies.is_empty() {
        let cookie_map = parsed.cookie_map(req_header);
        for (cookie_key, matcher) in &rule.cookies {
            let matched = cookie_map
                .get(cookie_key)
                .map(|val| matcher.matches(val))
                .unwrap_or(false);
            if !matched {
                return false;
            }
        }
    }

    if let Some(pct) = rule.percentage {
        if pct == 0 {
            return false;
        }
        if pct < 100 {
            let roll: u8 = random_range(1..=100);
            if roll > pct {
                return false;
            }
        }
    }

    true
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
