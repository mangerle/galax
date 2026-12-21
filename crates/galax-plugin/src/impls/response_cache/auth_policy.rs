//! 响应缓存认证请求隔离策略（Fail-Closed 防止跨用户泄露）。

use pingora::http::RequestHeader;

use super::config::{CacheEntry, PendingCacheState};
use super::runtime::ResponseCacheRuntime;
use crate::context::{PluginCtx, RequestInfo};

/// 认证请求在响应缓存中的隔离策略（强类型枚举，杜绝不同认证维度失配时的跨用户泄露）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthCachePolicy {
    /// 无认证凭据的公开请求，允许常规共享缓存。
    Public,
    /// 请求携带的标准认证头（`Authorization` / `Cookie`）已全部纳入 `vary_headers`，
    /// 仅在上游响应显式允许共享缓存（如 `Cache-Control: public`）时可读写缓存。
    VaryAuthenticated,
    /// 携带了未被 `vary_headers` 完整覆盖的标准认证头，或携带了 `ApiKey`/`ApiSignature`/
    /// query/已剥离等非标准认证凭据，强制 Fail-Closed 禁止读写共享缓存。
    NeverCache,
}

pub(super) fn evaluate_auth_cache_policy(
    request: &RequestHeader,
    ctx: &PluginCtx,
    runtime: &ResponseCacheRuntime,
) -> AuthCachePolicy {
    if crate::impls::has_custom_auth_credentials(ctx) || crate::impls::original_query(ctx).is_some()
    {
        return AuthCachePolicy::NeverCache;
    }
    let has_authorization = request.headers.contains_key(http::header::AUTHORIZATION);
    let has_cookie = request.headers.contains_key(http::header::COOKIE);
    if !has_authorization && !has_cookie {
        return if ctx.has_auth_credentials() {
            AuthCachePolicy::NeverCache
        } else {
            AuthCachePolicy::Public
        };
    }
    let vary_has_authorization = runtime.vary_headers.contains(&http::header::AUTHORIZATION);
    let vary_has_cookie = runtime.vary_headers.contains(&http::header::COOKIE);
    if (!has_authorization || vary_has_authorization) && (!has_cookie || vary_has_cookie) {
        AuthCachePolicy::VaryAuthenticated
    } else {
        AuthCachePolicy::NeverCache
    }
}

pub(super) fn authenticated_cache_entry_can_serve(
    entry: &CacheEntry,
    auth_policy: AuthCachePolicy,
) -> bool {
    match auth_policy {
        AuthCachePolicy::Public => true,
        AuthCachePolicy::NeverCache => false,
        AuthCachePolicy::VaryAuthenticated => {
            cache_control_allows_shared_auth(entry.headers.iter().find_map(|(name, value)| {
                (name == http::header::CACHE_CONTROL)
                    .then(|| value.to_str().ok())
                    .flatten()
            }))
        }
    }
}

pub(super) fn authenticated_response_is_cacheable(
    ctx: &PluginCtx,
    cache_control: Option<&str>,
) -> bool {
    let Some(state) = ctx.get_state::<PendingCacheState>() else {
        return true;
    };
    if !state.has_auth_header {
        return true;
    }
    cache_control_allows_shared_auth(cache_control)
}

/// 按 RFC 9111 指令粒度精确判定 `Cache-Control` 是否允许共享缓存认证响应（排除 `s-maxage=0` 与扩展指令子串误判）。
pub(super) fn cache_control_allows_shared_auth(cache_control: Option<&str>) -> bool {
    let Some(cc) = cache_control else {
        return false;
    };
    cc.split(',').any(|raw_dir| {
        let dir = raw_dir.trim();
        if dir.eq_ignore_ascii_case("public") || dir.eq_ignore_ascii_case("must-revalidate") {
            return true;
        }
        if let Some((name, val)) = dir.split_once('=')
            && name.trim().eq_ignore_ascii_case("s-maxage")
        {
            let trimmed_val = val.trim().trim_matches('"');
            return trimmed_val.parse::<u64>().is_ok_and(|secs| secs > 0);
        }
        false
    })
}
