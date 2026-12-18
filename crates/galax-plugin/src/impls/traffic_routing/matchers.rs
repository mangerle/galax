use std::borrow::Cow;
use std::sync::Arc;

use http::header::{COOKIE, HeaderName};
use pingora::proxy::Session;
use rand::random_range;

use galax_plugin_schema::parse_header_name;
use galax_plugin_schema::traffic_routing::HeaderMatch;
pub use galax_plugin_schema::traffic_routing::RoutingRule;

/// 编译后的流量路由规则：请求头名在构建期完成解析，查询参数与 Cookie 匹配键预先转存为紧凑切片。
pub(crate) struct CompiledRoutingRule {
    pub(crate) target_tag: Arc<str>,
    headers: Vec<(HeaderName, HeaderMatch)>,
    query: Vec<(String, HeaderMatch)>,
    cookies: Vec<(String, HeaderMatch)>,
    percentage: Option<u8>,
}

impl CompiledRoutingRule {
    /// 校验并编译单条规则配置；非法请求头名返回中文错误。
    pub(crate) fn compile(rule: RoutingRule) -> anyhow::Result<Self> {
        let mut headers = Vec::with_capacity(rule.headers.len());
        for (name, matcher) in rule.headers {
            headers.push((
                parse_header_name(&name, "TrafficRouting 规则 headers 键")?,
                matcher,
            ));
        }
        Ok(Self {
            target_tag: Arc::from(rule.target_tag),
            headers,
            query: rule.query.into_iter().collect(),
            cookies: rule.cookies.into_iter().collect(),
            percentage: rule.percentage,
        })
    }
}

/// 流量路由规则运行时匹配扩展（配置结构体位于 schema crate，匹配逻辑保留在插件侧）。
pub trait RoutingRuleMatcher {
    /// 评估请求是否命中此流量路由规则（独立调用入口，兼容单测）。
    fn matches(&self, session: &Session) -> bool;
}

impl RoutingRuleMatcher for RoutingRule {
    fn matches(&self, session: &Session) -> bool {
        let Ok(compiled) = CompiledRoutingRule::compile(self.clone()) else {
            return false;
        };
        let header = session.req_header();
        let mut parsed = ParsedRequestContext::new(header);
        matches_with_ctx(&compiled, &mut parsed)
    }
}

/// 评估请求是否命中编译后的流量路由规则，复用单请求级 Query/Cookie 懒解析缓存。
pub(crate) fn matches_with_ctx(
    rule: &CompiledRoutingRule,
    parsed: &mut ParsedRequestContext<'_>,
) -> bool {
    let req_header = parsed.header;

    for (header_name, matcher) in &rule.headers {
        let matched = req_header
            .headers
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .map(|val| matcher.matches(val))
            .unwrap_or(false);
        if !matched {
            return false;
        }
    }

    if !rule.query.is_empty() {
        for (query_key, matcher) in &rule.query {
            if !parsed.query_matches(query_key, matcher) {
                return false;
            }
        }
    }

    if !rule.cookies.is_empty() {
        for (cookie_key, matcher) in &rule.cookies {
            if !parsed.cookie_matches(cookie_key, matcher) {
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
pub(crate) struct ParsedRequestContext<'a> {
    header: &'a http::request::Parts,
    query: Option<Vec<(Cow<'a, str>, Cow<'a, str>)>>,
    cookies: Option<Vec<(Cow<'a, str>, Cow<'a, str>)>>,
}

impl<'a> ParsedRequestContext<'a> {
    pub(crate) fn new(header: &'a http::request::Parts) -> Self {
        Self {
            header,
            query: None,
            cookies: None,
        }
    }

    fn query_matches(&mut self, key: &str, matcher: &HeaderMatch) -> bool {
        let header = self.header;
        let pairs = self.query.get_or_insert_with(|| {
            let Some(query) = header.uri.query() else {
                return Vec::new();
            };
            let mut pairs = Vec::with_capacity(query.len() / 8 + 1);
            pairs.extend(url::form_urlencoded::parse(query.as_bytes()));
            pairs
        });
        pairs
            .iter()
            .rev()
            .find(|(name, _)| name.as_ref() == key)
            .is_some_and(|(_, value)| matcher.matches(value.as_ref()))
    }

    fn cookie_matches(&mut self, key: &str, matcher: &HeaderMatch) -> bool {
        let header = self.header;
        let pairs = self.cookies.get_or_insert_with(|| parse_cookies(header));
        pairs
            .iter()
            .rev()
            .find(|(name, _)| name.as_ref() == key)
            .is_some_and(|(_, value)| matcher.matches(value.as_ref()))
    }
}

/// 解析请求中的所有 Cookie 头为借用键值对（使用 get_all 兼容 HTTP/2 多 Cookie 头拆分）。
fn parse_cookies<'a>(header: &'a http::request::Parts) -> Vec<(Cow<'a, str>, Cow<'a, str>)> {
    let header_count = header.headers.get_all(COOKIE).iter().count();
    let mut pairs = Vec::with_capacity(header_count.saturating_mul(4));
    for val in header.headers.get_all(COOKIE) {
        if let Ok(cookie_str) = val.to_str() {
            for pair in cookie_str.split(';') {
                let trimmed = pair.trim();
                if let Some((k, v)) = trimmed.split_once('=') {
                    pairs.push((Cow::Borrowed(k.trim()), Cow::Borrowed(v.trim())));
                }
            }
        }
    }
    pairs
}
