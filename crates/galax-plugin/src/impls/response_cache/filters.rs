use super::*;
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::{PluginCtx, RequestInfo};
use crate::headers::X_CACHE;
use crate::impls::u64_header_value;
use crate::runtime::PluginBuildContext;
use crate::traits::{
    GatewayPlugin, HookOutput, PluginAction, PluginErrorPolicy, PluginPhase, PluginPhases,
    ResponseBodyAction, ShortCircuitHeader,
};
use bytes::Bytes;
use http::HeaderValue;
use http::header::{AGE, CONTENT_LENGTH, ETAG, HeaderName, LAST_MODIFIED};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// 过期条目扫描节流间隔上限：仅在缓存请求上周期性触发，避免每次请求全量遍历。
const EXPIRED_SWEEP_INTERVAL_MS: u64 = 30_000;

/// 周期性扫描并主动清理已过期缓存条目：全局节流且单线程抢占执行，避免请求热路径重复扫描。
fn maybe_sweep_expired_entries(cache: &mini_moka::sync::Cache<ResponseCacheKey, Arc<CacheEntry>>) {
    static PROCESS_START: OnceLock<Instant> = OnceLock::new();
    static LAST_SWEEP_MS: AtomicU64 = AtomicU64::new(0);
    let now = Instant::now();
    let elapsed_ms = PROCESS_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let last = LAST_SWEEP_MS.load(Ordering::Relaxed);
    if elapsed_ms.saturating_sub(last) < EXPIRED_SWEEP_INTERVAL_MS {
        return;
    }
    if LAST_SWEEP_MS
        .compare_exchange(last, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        config::sweep_expired_entries(cache, now);
    }
}

impl GatewayPlugin for ResponseCachePlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
        if let Some(pool) = context.response_cache() {
            self.cache.attach_shared_pool(pool.as_ref());
        }
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
            | PluginPhases::RESPONSE_FILTER
            | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::ResponseFilter | PluginPhase::ResponseBodyFilter => {
                PluginErrorPolicy::FailOpen
            }
            _ => phase.default_error_policy(),
        }
    }

    fn fork_with_config(
        &self,
        args: Option<&serde_json::Value>,
    ) -> crate::PluginResult<Option<Arc<dyn GatewayPlugin>>> {
        let config: ResponseCacheConfig = crate::parse_plugin_config("ResponseCache", args)?;
        if config.max_memory_bytes != self.max_memory_bytes
            || config.max_entries != self.max_entries
        {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self {
            cache: self.cache.fork_shared(),
            runtime: build_runtime(&config)
                .map_err(|error| crate::PluginError::construction(META.name, error))?,
            max_memory_bytes: config.max_memory_bytes,
            max_entries: config.max_entries,
            body_budget: self.body_budget.clone(),
        })))
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let request = session.req_header();
            if !self.request_is_cacheable(request) {
                return Ok(PluginAction::Continue);
            }
            let auth_policy = evaluate_auth_cache_policy(request, ctx, &self.runtime);
            if matches!(auth_policy, AuthCachePolicy::NeverCache) {
                return Ok(PluginAction::Continue);
            }
            let method = request.method.as_str();
            let host = request
                .headers
                .get(http::header::HOST)
                .and_then(|value| value.to_str().ok())
                .or_else(|| request.uri.host());
            let cache_key = self.build_scoped_cache_key(
                ctx.route_id(),
                host,
                method,
                request.uri.path(),
                request.uri.query(),
                Some(&request.headers),
            );
            if let Some(action) = self.cached_hit_action(request, &cache_key, auth_policy) {
                return Ok(action);
            }
            let requires_shared_auth_header =
                matches!(auth_policy, AuthCachePolicy::VaryAuthenticated);
            ctx.set_state(self.pending_state(cache_key, requires_shared_auth_header));
            Ok(PluginAction::Continue)
        })())
    }

    fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let runtime = &self.runtime;
        let _ = upstream_response.insert_header(X_CACHE, HeaderValue::from_static("MISS"));
        let status = upstream_response.status.as_u16();
        if !runtime.cacheable_status.contains(&status)
            || upstream_response
                .headers
                .contains_key(http::header::SET_COOKIE)
        {
            mark_skip(ctx);
            return Ok(());
        }
        if let Some(vary) = disallowed_vary(&upstream_response.headers, &runtime.vary_headers) {
            log::debug!(
                "ResponseCache: 上游响应包含未在 vary_headers 中配置的 Vary 维度 [{}], 拒绝缓存 (Fail-Closed)",
                vary
            );
            mark_skip(ctx);
            return Ok(());
        }

        let cache_control = joined_cache_control(&upstream_response.headers);
        if !authenticated_response_is_cacheable(ctx, cache_control.as_deref()) {
            mark_skip(ctx);
            return Ok(());
        }
        let (cacheable, ttl) =
            Self::parse_cache_control(cache_control.as_deref(), runtime.default_ttl_secs);
        if !cacheable || ttl.is_zero() {
            mark_skip(ctx);
            return Ok(());
        }
        self.activate_pending_response(ctx, upstream_response, status, ttl);
        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<ResponseBodyAction> {
        let Some(state) = ctx.get_state_mut::<PendingCacheState>() else {
            return Ok(ResponseBodyAction::Continue);
        };
        let Some(pending) = state.response.as_mut() else {
            return Ok(ResponseBodyAction::Continue);
        };
        match pending.collector.tap_chunk(body.as_ref(), end_of_stream) {
            BufferResult::Buffering => {}
            BufferResult::Exceeded { .. } | BufferResult::BudgetExhausted => {
                log::debug!("ResponseCache: 响应体超出 max_body_size 或预算上限, 放弃本次缓存写入");
                state.response = None;
            }
            BufferResult::Completed(collected_body) => {
                self.store_completed_entry(&state.cache_key, pending, collected_body);
                state.response = None;
            }
        }
        Ok(ResponseBodyAction::Continue)
    }
}

impl ResponseCachePlugin {
    pub(super) fn request_is_cacheable(&self, request: &RequestHeader) -> bool {
        if !self
            .runtime
            .cacheable_methods
            .iter()
            .any(|method| method == request.method.as_str())
        {
            return false;
        }
        // 合并检查全部请求侧 Cache-Control 与 Pragma 同名头，避免多行头绕过缓存旁路指令
        let cache_control_bypass = request
            .headers
            .get_all(http::header::CACHE_CONTROL)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(should_bypass_cache);
        let pragma_bypass = request
            .headers
            .get_all(http::header::PRAGMA)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("no-cache"))
            });
        !cache_control_bypass && !pragma_bypass
    }

    fn cached_hit_action(
        &self,
        request: &RequestHeader,
        cache_key: &ResponseCacheKey,
        auth_policy: AuthCachePolicy,
    ) -> Option<PluginAction> {
        let cache = self.cache.get();
        maybe_sweep_expired_entries(cache);
        let entry = cache.get(cache_key)?;
        let now = Instant::now();
        if entry.is_expired(now) || !authenticated_cache_entry_can_serve(&entry, auth_policy) {
            return None;
        }
        let age_secs = now.saturating_duration_since(entry.created_at).as_secs();
        log::debug!(
            "ResponseCache: 命中缓存 Key [{}] (Age: {}s)",
            cache_key,
            age_secs
        );
        conditional_not_modified_action(request, &entry, cache_key, age_secs)
            .or_else(|| Some(full_cache_hit_action(&entry, cache_key, age_secs)))
    }

    pub(super) fn pending_state(
        &self,
        cache_key: ResponseCacheKey,
        has_auth_header: bool,
    ) -> PendingCacheState {
        PendingCacheState {
            cache_key,
            has_auth_header,
            response: None,
        }
    }

    pub(super) fn activate_pending_response(
        &self,
        ctx: &mut PluginCtx,
        upstream_response: &ResponseHeader,
        status: u16,
        ttl: Duration,
    ) {
        let Some(state) = ctx.get_state_mut::<PendingCacheState>() else {
            return;
        };
        let etag = upstream_response
            .headers
            .get(http::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let last_modified = upstream_response
            .headers
            .get(http::header::LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let headers: Vec<_> = upstream_response
            .headers
            .iter()
            .filter(|(name, _)| !is_hop_by_hop_cache_header(name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let content_length_hint = upstream_response
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        state.response = Some(PendingCacheResponse {
            status,
            headers: Arc::from(headers),
            etag,
            last_modified,
            ttl,
            collector: BodyBufferCollector::with_budget_and_capacity(
                self.runtime.max_body_size,
                self.body_budget.get(),
                content_length_hint,
            ),
        });
    }

    fn store_completed_entry(
        &self,
        cache_key: &ResponseCacheKey,
        pending: &PendingCacheResponse,
        collected_body: Bytes,
    ) {
        let entry = CacheEntry {
            status: pending.status,
            headers: pending.headers.clone(),
            body: collected_body,
            etag: pending.etag.clone(),
            last_modified: pending.last_modified.clone(),
            created_at: Instant::now(),
            ttl: pending.ttl,
        };
        log::debug!(
            "ResponseCache: 成功存入缓存 Key [{}], 大小: {} 字节, TTL: {}s",
            cache_key,
            entry.body.len(),
            entry.ttl.as_secs()
        );
        self.cache.get().insert(cache_key.clone(), Arc::new(entry));
    }
}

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

fn authenticated_cache_entry_can_serve(entry: &CacheEntry, auth_policy: AuthCachePolicy) -> bool {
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

fn cache_control_allows_shared_auth(cache_control: Option<&str>) -> bool {
    let Some(cc) = cache_control else {
        return false;
    };
    config::contains_ascii_ignore_case(cc, "public")
        || config::contains_ascii_ignore_case(cc, "s-maxage")
        || config::contains_ascii_ignore_case(cc, "must-revalidate")
}

fn conditional_not_modified_action(
    request: &RequestHeader,
    entry: &CacheEntry,
    cache_key: &ResponseCacheKey,
    age_secs: u64,
) -> Option<PluginAction> {
    if let Some(etag) = entry.etag.as_ref()
        && request
            .headers
            .get(http::header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| matches_if_none_match(value, etag))
    {
        return Some(not_modified_action(ETAG, etag, cache_key, age_secs));
    }
    if let Some(last_modified) = entry.last_modified.as_ref()
        && request
            .headers
            .get(http::header::IF_MODIFIED_SINCE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| is_not_modified_since(value, last_modified))
    {
        return Some(not_modified_action(
            LAST_MODIFIED,
            last_modified,
            cache_key,
            age_secs,
        ));
    }
    None
}

fn not_modified_action(
    validator: HeaderName,
    value: &str,
    cache_key: &ResponseCacheKey,
    age_secs: u64,
) -> PluginAction {
    let validator_str = if validator == ETAG {
        "ETag"
    } else {
        "Last-Modified"
    };
    let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(3);
    if let Ok(hv) = HeaderValue::from_str(value) {
        headers.push((validator, hv));
    }
    if let Some(age_hv) = u64_header_value(age_secs) {
        headers.push((AGE, age_hv));
    }
    headers.push((
        HeaderName::from_static("x-cache"),
        HeaderValue::from_static("HIT"),
    ));
    PluginAction::ShortCircuit {
        status: 304,
        body: Bytes::new(),
        headers: Some(headers.into()),
        reason: Some(Cow::Owned(format!(
            "命中响应缓存 ({validator_str} 条件验证 304, Key: {cache_key})"
        ))),
    }
}

fn full_cache_hit_action(
    entry: &CacheEntry,
    cache_key: &ResponseCacheKey,
    age_secs: u64,
) -> PluginAction {
    let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(entry.headers.len() + 2);
    for (name, value) in entry.headers.iter() {
        headers.push((name.clone(), value.clone()));
    }
    if let Some(age_hv) = u64_header_value(age_secs) {
        headers.push((AGE, age_hv));
    }
    headers.push((
        HeaderName::from_static("x-cache"),
        HeaderValue::from_static("HIT"),
    ));
    PluginAction::ShortCircuit {
        status: entry.status,
        body: entry.body.clone(),
        headers: Some(headers.into()),
        reason: Some(Cow::Owned(format!(
            "命中响应缓存 (Key: {cache_key}, Age: {age_secs}s)"
        ))),
    }
}

pub(super) fn disallowed_vary(
    headers: &http::HeaderMap,
    configured_vary: &[HeaderName],
) -> Option<String> {
    headers
        .get_all(http::header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find(|value| {
            !value.is_empty()
                && (*value == "*"
                    || !configured_vary
                        .iter()
                        .any(|header| header.as_str().eq_ignore_ascii_case(value)))
        })
        .map(str::to_ascii_lowercase)
}

fn joined_cache_control(headers: &http::HeaderMap) -> Option<String> {
    let parts: Vec<&str> = headers
        .get_all(http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn is_hop_by_hop_cache_header(name: &str) -> bool {
    [
        "connection",
        "transfer-encoding",
        "upgrade",
        "set-cookie",
        "x-cache",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

fn mark_skip(ctx: &mut PluginCtx) {
    if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
        state.response = None;
    }
}
