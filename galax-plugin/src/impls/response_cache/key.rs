use std::fmt::{Display, Formatter, Result as FmtResult};

use super::ResponseCacheRuntime;

/// 类型化响应缓存键，避免普通字符串与业务标识混用。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResponseCacheKey(Box<str>);

/// 缓存 Key 的作用域。
#[derive(Debug, Clone, Copy)]
pub(super) enum CacheKeyScope<'a> {
    /// 公开测试/诊断入口使用的无路由作用域。
    Shared,
    /// 数据面请求使用的路由作用域。
    Route(&'a str),
}

/// 构造响应缓存 Key 所需的请求视图。
pub(super) struct ResponseCacheKeyInput<'a> {
    pub runtime: &'a ResponseCacheRuntime,
    pub host: Option<&'a str>,
    pub method: &'a str,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub headers: Option<&'a http::HeaderMap>,
    pub scope: CacheKeyScope<'a>,
}

impl ResponseCacheKey {
    /// 返回缓存键文本。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn build(input: ResponseCacheKeyInput<'_>) -> Self {
        let ResponseCacheKeyInput {
            runtime,
            host,
            method,
            path,
            query,
            headers,
            scope,
        } = input;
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

        if let CacheKeyScope::Route(scope) = scope {
            // 默认响应缓存是进程级共享池。路由 ID 必须进入 Key，否则同 Host/Path
            // 但由不同谓词命中的两个路由可能互相复用响应。
            push_len_prefixed(&mut key, "scope", scope);
            push_len_prefixed(&mut key, "config", &runtime.namespace);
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

/// 以长度前缀写入一个由外部标识组成的 Key 片段，避免分隔符碰撞。
fn push_len_prefixed(target: &mut String, name: &str, value: &str) {
    target.push('[');
    target.push_str(name);
    target.push(':');
    target.push_str(&value.len().to_string());
    target.push(':');
    target.push_str(value);
    target.push(']');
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
