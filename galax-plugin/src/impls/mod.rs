/// 插件配置共用默认值:bool 字段的 serde 默认值函数(默认 true)。
/// 各插件多处重复定义同一函数(旧实现 6 份拷贝),统一收敛于此。
pub(crate) fn default_true() -> bool {
    true
}

pub mod adaptive_concurrency;
pub mod api_key;
pub mod api_signature;
pub mod basic_auth;
pub mod body_size_limit;
pub mod canary_split;
pub mod circuit_breaker;
pub mod client_ip;
pub mod compression;
pub mod concurrency_limit;
pub mod cors;
pub mod debug_headers;
pub mod fault_injection;
pub mod gray_release;
pub mod grpc;
pub mod header;
pub mod ip_restriction;
pub mod jwt;
pub mod mock;
pub mod rate_limit;
pub mod redirect;
pub mod request_decompression;
pub mod request_id;
pub mod request_transform;
pub mod request_validator;
pub mod response_cache;
pub mod response_transform;
pub mod time_based_access;
pub mod traffic_coloration;
pub mod traffic_lane;
pub mod traffic_mirror;
pub mod transform_ops;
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
pub use gray_release::GrayReleasePlugin;
pub use grpc::GrpcGovernancePlugin;
pub use header::HeaderPlugin;
pub use ip_restriction::IpRestrictionPlugin;
pub use jwt::JwtPlugin;
pub use mock::MockPlugin;
pub use rate_limit::RateLimitPlugin;
pub use redirect::RedirectPlugin;
pub use request_decompression::RequestDecompressionPlugin;
pub use request_id::RequestIdPlugin;
pub use request_transform::RequestTransformPlugin;
pub use request_validator::RequestValidatorPlugin;
pub use response_cache::ResponseCachePlugin;
pub use response_transform::ResponseTransformPlugin;
pub use time_based_access::TimeBasedAccessPlugin;
pub use traffic_coloration::TrafficColorationPlugin;
pub use traffic_lane::TrafficLanePlugin;
pub use traffic_mirror::TrafficMirrorPlugin;
pub use transform_ops::TransformOp;
pub use waf_lite::WafLitePlugin;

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
        let decoded = galax_common::url_util::percent_decode(key);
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
