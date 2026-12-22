/// 可幂等释放的并发守卫载荷契约（由具体插件定义释放副作用）。
pub(crate) trait ReleaseAction {
    fn on_release(&self);
}

/// 通用幂等原子释放守卫：确保在显式 `release()` 或 `Drop` 时至多执行一次释放回调。
///
/// # 设计原理（Why）
/// 收敛 `ConcurrencyLimit` 与 `AdaptiveConcurrency` 重复的 `AtomicBool` CAS 抢占与 `Drop`
/// 样板；通过零大小特型静态分派保留内联存储体积（无 `FnOnce` 胖指针开销）。
pub(crate) struct AtomicReleaseGuard<T: ReleaseAction> {
    payload: T,
    released: std::sync::atomic::AtomicBool,
}

impl<T: ReleaseAction> AtomicReleaseGuard<T> {
    #[inline]
    pub(super) fn new(payload: T) -> Self {
        Self {
            payload,
            released: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 抢占唯一释放权并执行释放逻辑；重复调用及后续 `Drop` 均保证幂等跳过。
    #[inline]
    pub(super) fn release(&self) {
        if !self
            .released
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.payload.on_release();
        }
    }
}

impl<T: ReleaseAction> Drop for AtomicReleaseGuard<T> {
    #[inline]
    fn drop(&mut self) {
        self.release();
    }
}

/// 判断 HTTP 头名是否属于认证/凭据敏感头（统一用于日志脱敏与流量镜像剥离，消除双份清单不一致）。
#[inline]
pub(super) fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("set-cookie")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("x-signature")
        || name.eq_ignore_ascii_case("x-auth-token")
        || name.eq_ignore_ascii_case("x-access-token")
}

/// 零堆分配 ASCII 大小写不敏感前缀剥离（含 UTF-8 字符边界安全检查）。
#[inline]
pub(super) fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// 非 Form 模式下的原始 query 键值对迭代器（逐对 percent-decode）。
struct RawQueryPairs<'a> {
    inner: std::str::Split<'a, char>,
}

impl<'a> Iterator for RawQueryPairs<'a> {
    type Item = (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let pair = self.inner.by_ref().next()?;
            if let Some((k, v)) = pair.split_once('=') {
                return Some((
                    std::borrow::Cow::Owned(galax_model::url_util::percent_decode(k)),
                    std::borrow::Cow::Owned(galax_model::url_util::percent_decode(v)),
                ));
            }
        }
    }
}

/// 静态分派的 query 键值对来源，避免每请求 `Box<dyn Iterator>` 堆分配。
enum QueryPairSource<'a> {
    Form(url::form_urlencoded::Parse<'a>),
    Raw(RawQueryPairs<'a>),
}

impl<'a> Iterator for QueryPairSource<'a> {
    type Item = (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Form(iter) => iter.next(),
            Self::Raw(iter) => iter.next(),
        }
    }
}

/// 返回 query 串中指定参数名的全部非空取值（先解码再 trim，按模式决定是否将 `+` 视为 Form 空格）。
pub(super) fn query_values<'a>(
    query: &'a str,
    name: &'a str,
    decode_form_plus: bool,
) -> impl Iterator<Item = std::borrow::Cow<'a, str>> + 'a {
    let raw_pairs = if decode_form_plus {
        QueryPairSource::Form(url::form_urlencoded::parse(query.as_bytes()))
    } else {
        QueryPairSource::Raw(RawQueryPairs {
            inner: query.split('&'),
        })
    };
    raw_pairs
        .filter(move |(k, _)| k == name)
        .filter_map(|(_, v)| match v {
            std::borrow::Cow::Borrowed(b) => {
                let t = b.trim();
                (!t.is_empty()).then_some(std::borrow::Cow::Borrowed(t))
            }
            std::borrow::Cow::Owned(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else if t.len() == s.len() {
                    Some(std::borrow::Cow::Owned(s))
                } else {
                    Some(std::borrow::Cow::Owned(t.to_string()))
                }
            }
        })
}

pub mod adaptive_concurrency;
pub mod api_key;
pub mod api_signature;
pub mod basic_auth;
mod body_pipeline;
pub mod body_size_limit;
pub mod canary_split;
pub mod circuit_breaker;
pub mod client_ip;
pub mod compression;
pub mod concurrency_limit;
pub mod cors;
pub mod debug_headers;
pub mod ext_authz;
pub mod fault_injection;
pub mod grpc;
pub mod header;
pub mod ip_restriction;
pub mod jwt;
pub mod mock;
pub mod oidc_auth;
pub mod rate_limit;
pub mod redirect;
pub mod request_decompression;
pub mod request_id;
pub mod request_transform;
pub mod request_validator;
pub mod response_cache;
pub mod response_transform;
pub mod rule_expr;
pub mod time_based_access;
pub mod traffic_mirror;
pub mod traffic_routing;
pub mod transform_ops;
mod transform_patch;
mod validator_selective;
pub mod waf_lite;

pub use adaptive_concurrency::AdaptiveConcurrencyPlugin;
pub use api_key::ApiKeyPlugin;
pub use api_signature::ApiSignaturePlugin;
pub use basic_auth::BasicAuthPlugin;
pub use body_size_limit::BodySizeLimitPlugin;
pub use canary_split::CanarySplitPlugin;
pub use circuit_breaker::CircuitBreakerPlugin;
pub use compression::CompressionPlugin;
pub use concurrency_limit::ConcurrencyLimitPlugin;
pub use cors::CorsPlugin;
pub use debug_headers::DebugHeadersPlugin;
pub use fault_injection::FaultInjectionPlugin;
pub use grpc::GrpcGovernancePlugin;
pub use header::HeaderPlugin;
pub use ip_restriction::IpRestrictionPlugin;
pub use jwt::JwtPlugin;
pub use mock::MockPlugin;
pub use oidc_auth::OidcAuthPlugin;
pub use rate_limit::RateLimitPlugin;
pub use redirect::RedirectPlugin;
pub use request_decompression::RequestDecompressionPlugin;
pub use request_id::RequestIdPlugin;
pub use request_transform::RequestTransformPlugin;
pub use request_validator::RequestValidatorPlugin;
pub use response_cache::{ResponseCachePlugin, ResponseCachePool};
pub use response_transform::ResponseTransformPlugin;
pub use time_based_access::TimeBasedAccessPlugin;
pub use traffic_mirror::TrafficMirrorPlugin;
pub use traffic_routing::TrafficRoutingPlugin;
pub use transform_ops::TransformOp;
pub use waf_lite::WafLitePlugin;

/// 在栈上将正整数编码为 `HeaderValue`，避免 `Retry-After` / `Age` 等响应头编码的临时堆 `String` 分配。
#[inline]
pub(super) fn u64_header_value(mut n: u64) -> Option<http::HeaderValue> {
    let mut buf = [0u8; 20];
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    http::HeaderValue::from_bytes(&buf[idx..]).ok()
}

/// 循环移除请求头中的全部同名多值条目（走 Pingora `remove_header` 保持 `CaseMap` 一致），
/// 防止仅删首行导致后续同名伪造头或凭据头泄漏至上游。
#[inline]
pub(super) fn remove_all_req_headers(
    req: &mut pingora::http::RequestHeader,
    header_name: &http::header::HeaderName,
) {
    while req.remove_header(header_name).is_some() {}
}

/// 循环移除响应头中的全部同名多值条目，防止上游自带多行同头残留逃逸剥离策略。
#[inline]
pub(super) fn remove_all_resp_headers(
    resp: &mut pingora::http::ResponseHeader,
    header_name: &http::header::HeaderName,
) {
    while resp.remove_header(header_name).is_some() {}
}

/// 安全向下游请求注入身份/属性头：先循环移除客户端可能伪造的同名头，再校验并写入新值。
///
/// 收敛 `ApiKey`、`BasicAuth`、`Jwt` 等认证插件重复的防伪造头注入逻辑。
pub(super) fn inject_header_safely(
    session: &mut pingora::proxy::Session,
    header_name: &http::header::HeaderName,
    value: &str,
    plugin_name: &str,
) {
    let req = session.req_header_mut();
    remove_all_req_headers(req, header_name);
    match http::HeaderValue::from_str(value) {
        Ok(hv) => {
            let _ = req.insert_header(header_name.clone(), hv);
        }
        Err(e) => {
            log::warn!(
                "{plugin_name} 注入头 [{}] 失败(值含非法字符): {:?}",
                header_name,
                e
            );
        }
    }
}

/// 用新的 query 串重建 URI(保留原 scheme/authority/path;query 为空时去掉 '?')。
/// 重建失败(理论不可达:原 URI 合法)返回 None,调用方保持原 URI。
///
/// 提取到此处供 Jwt / ApiKey 等需要做 query 凭证剥离的插件共用,
/// 消除此前在 `jwt.rs` 与 `api_key.rs` 各一份的重复实现。
pub(super) fn rebuild_uri_with_query(uri: &http::Uri, new_query: &str) -> Option<http::Uri> {
    let mut parts = uri.clone().into_parts();
    if let Some(pq) = parts.path_and_query {
        let path = pq.path().to_string();
        let pq_str = if new_query.is_empty() {
            path
        } else {
            format!("{}?{}", path, new_query)
        };
        let pq: http::uri::PathAndQuery = pq_str.parse().ok()?;
        parts.path_and_query = Some(pq);
    }
    http::Uri::from_parts(parts).ok()
}

/// 从 query 串中剔除指定参数(凭证剥离用),返回剔除后的 query 串;
/// 无匹配参数时返回 None(调用方保持原 URI 零改动)。
///
/// key 做 percent-decode 后比较(与认证侧解析同口径,percent-encoded 参数名
/// 如 `?to%6Ben=xxx` 在认证与剥离两侧行为统一);其余 pair **按原始字节保留**
/// (不整体重编码——重编码会改变签名类插件的验签材料)。
///
/// `names` 取 `&[String]` 而非 `&[&str]`:ApiKey 剥离路径此前每请求把
/// query_names 的 String 列表 collect 成临时 `Vec<&str>`(一次堆分配),
/// 改传 `&self.query_names` 零分配;Jwt 侧 `std::slice::from_ref` 同样零分配。
///
/// 提取到此处供 Jwt / ApiKey 共用,消除此前两套实现的分叉
/// (jwt 用自定义 percent_decode,api_key 用 form_urlencoded,行为已对齐)。
pub(super) fn strip_query_keys(query: &str, names: &[String]) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut removed_any = false;
    for pair in query.split('&') {
        let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
        let decoded = galax_model::url_util::percent_decode(key);
        if names.contains(&decoded) {
            removed_any = true;
        } else if !pair.is_empty() {
            kept.push(pair);
        }
    }
    if removed_any {
        Some(kept.join("&"))
    } else {
        None
    }
}

/// 凭证剥离前的原始 query 快照（供签名类插件验签与缓存隔离读取）。
struct OriginalQuerySnapshot(String);

/// 构造可零分配克隆的共享头名 `Bytes`。
///
/// # 设计原理（Why）
/// Pingora 的 `insert_header` / `append_header` 会按头名大小写映射重新解析头名并从
/// `HeaderName` 复制一份大小写字节；将插件配置期已解析的头名预编码为共享 `Bytes`
/// 后，热路径只做引用计数递增即可传入 Pingora，避免每请求重复分配头名字节。
#[inline]
pub(super) fn shared_header_name_bytes(name: &http::header::HeaderName) -> bytes::Bytes {
    bytes::Bytes::copy_from_slice(name.as_str().as_bytes())
}

/// 标记当前请求携带非标准或已剥离的认证凭据（认证插件通用共享语义）。
pub(crate) fn mark_custom_auth_credentials(ctx: &mut crate::context::PluginCtx) {
    ctx.set_custom_auth_credentials();
}

/// 当前请求是否携带非标准或已剥离的认证凭据。
pub(crate) fn has_custom_auth_credentials(ctx: &crate::context::PluginCtx) -> bool {
    ctx.has_custom_auth_credentials()
}

/// 若尚未记录原始 query 串则写入（供凭证剥离插件在改写 URI 前快照）。
fn ensure_original_query(ctx: &mut crate::context::PluginCtx, query: &str) {
    if ctx.extension::<OriginalQuerySnapshot>().is_none() {
        ctx.set_extension(OriginalQuerySnapshot(query.to_string()));
    }
}

/// 返回凭证剥离前的原始 query 串。
pub(crate) fn original_query<'a>(ctx: &'a crate::context::PluginCtx) -> Option<&'a str> {
    ctx.extension::<OriginalQuerySnapshot>()
        .map(|snapshot| snapshot.0.as_str())
}

/// 从 URI query 串中剥离敏感凭证参数并回写 `session`，同时保留原始签名材料快照。
///
/// 收敛 `ApiKey` 与 `Jwt` 重复的 query 凭证剥离与原始 query 快照逻辑。
pub(super) fn strip_query_credentials(
    session: &mut pingora::proxy::Session,
    ctx: &mut crate::context::PluginCtx,
    names: &[String],
) {
    let uri = session.req_header().uri.clone();
    if let Some(query) = uri.query()
        && let Some(filtered) = strip_query_keys(query, names)
    {
        // 仅在真正移除了 query 凭据参数时才记录原始 query 快照，避免无凭据请求被 ResponseCache 误禁缓存。
        ensure_original_query(ctx, query);
        if let Some(new_uri) = rebuild_uri_with_query(&uri, &filtered) {
            session.req_header_mut().set_uri(new_uri);
        }
    }
}

/// 将 JSON Claim 值转为可注入请求头的字符串；数组取字符串元素以逗号拼接，null 返回 `None`。
///
/// 统一供 `Jwt` 与 `OidcAuth` 复用，避免两处 Claim 转换语义漂移。
pub(super) fn claim_to_header_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Null => None,
        serde_json::Value::Array(arr) => {
            let parts: Vec<&str> = arr.iter().filter_map(serde_json::Value::as_str).collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        serde_json::Value::Object(_) => Some(value.to_string()),
    }
}

/// 保证请求头取值仅含安全可见 ASCII 字符（`0x20..=0x7E`）；含非 ASCII 或控制字符时执行百分号编码。
///
/// 统一供 `Jwt` 与 `OidcAuth` 复用，防范 CRLF/非法字节注入并支持中文 Claim 透传。
pub(super) fn sanitize_header_value(value: &str) -> String {
    if value.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return value.to_string();
    }
    use std::fmt::Write;
    let mut encoded = String::with_capacity(value.len() * 2);
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            let _ = write!(&mut encoded, "%{b:02X}");
        }
    }
    encoded
}

/// 统一复用 schema 层的 HTTP 头名解析实现，消除插件侧重复解析与错误文案分叉。
pub(super) use galax_plugin_schema::parse_header_name;

/// 插件单元测试共用脚手架（收敛各插件测试中重复的 `tokio::io::duplex` + `Session::new_h1` 样板）。
#[cfg(test)]
pub(crate) mod test_support {
    use pingora::proxy::Session;
    use tokio::io::AsyncWriteExt;

    /// 构造仅挂载内存双工流、尚未读取请求头的空 `Session`（供仅测 body/response 切面的单测复用）。
    pub(crate) fn mock_empty_session() -> Session {
        let (_client, server) = tokio::io::duplex(1024);
        Session::new_h1(Box::new(server))
    }

    /// 使用原始 HTTP/1.1 报文快速构造已完成请求头解析的 `Session`。
    pub(crate) async fn mock_session(raw_http: &[u8]) -> Session {
        let (mut client, server) = tokio::io::duplex(raw_http.len().max(1024));
        client
            .write_all(raw_http)
            .await
            .expect("写入测试 HTTP 请求失败");
        let mut session = Session::new_h1(Box::new(server));
        session
            .read_request()
            .await
            .expect("解析测试 HTTP 请求头失败");
        session
    }
}
