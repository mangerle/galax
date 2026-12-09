use std::fmt::{Display, Formatter, Result as FmtResult};

use super::ResponseCacheRuntime;

/// 类型化响应缓存键，避免普通字符串与业务标识混用。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResponseCacheKey(Box<str>);

impl ResponseCacheKey {
    /// 返回缓存键文本。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn build(
        runtime: &ResponseCacheRuntime,
        host: Option<&str>,
        method: &str,
        path: &str,
        query: Option<&str>,
        headers: Option<&http::HeaderMap>,
        scoped: bool,
    ) -> Self {
        let query_len = query.map_or(0, str::len);
        let vary_name_len: usize = runtime.vary_headers.iter().map(String::len).sum();
        let capacity = 64usize
            .saturating_add(runtime.namespace.len())
            .saturating_add(host.map_or(0, str::len))
            .saturating_add(method.len())
            .saturating_add(path.len())
            .saturating_add(query_len)
            .saturating_add(vary_name_len);
        let mut key = String::with_capacity(capacity);

        if scoped {
            key.push('[');
            key.push_str(&runtime.namespace);
            key.push(']');
        }
        if let Some(host) = host {
            key.extend(host.chars().map(|ch| ch.to_ascii_lowercase()));
        }
        key.push(':');
        key.extend(method.chars().map(|ch| ch.to_ascii_uppercase()));
        key.push(':');
        key.push_str(path);

        if let Some(request_headers) = headers {
            let mut header_started = false;
            for header_name in &runtime.vary_headers {
                let mut values = request_headers
                    .get_all(header_name.as_str())
                    .iter()
                    .filter_map(|value| value.to_str().ok());
                let Some(first) = values.next() else {
                    continue;
                };
                key.push(if header_started { '&' } else { '#' });
                header_started = true;
                key.push_str(header_name);
                key.push('=');
                key.push_str(first);
                for value in values {
                    key.push(',');
                    key.push_str(value);
                }
            }
        }

        if !runtime.vary_query {
            return Self(key.into_boxed_str());
        }
        let Some(query) = query.filter(|query| !query.is_empty()) else {
            return Self(key.into_boxed_str());
        };
        let mut pairs = Vec::with_capacity(query.matches('&').count().saturating_add(1));
        pairs.extend(query.split('&').filter(|pair| !pair.is_empty()));
        if pairs.is_empty() {
            return Self(key.into_boxed_str());
        }
        pairs.sort_unstable();
        key.push('?');
        for (index, pair) in pairs.into_iter().enumerate() {
            if index > 0 {
                key.push('&');
            }
            key.push_str(pair);
        }
        Self(key.into_boxed_str())
    }
}

impl From<String> for ResponseCacheKey {
    fn from(value: String) -> Self {
        Self(value.into_boxed_str())
    }
}

impl From<&str> for ResponseCacheKey {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl Display for ResponseCacheKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(&self.0)
    }
}
