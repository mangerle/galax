/// Prometheus method 标签降基数:HTTP/1.1 允许任意扩展方法,客户端可直接用
/// 随机 token 构造 method;若原样作为标签,REQUESTS/REQUEST_DURATION 的基数
/// 将随流量无限膨胀(对比 MCP 侧 JSON-RPC 方法白名单 metric_method_label)。
/// 标准方法集合内保留原名,其余统一归并为 "other"。返回 &'static str 零分配。
pub(crate) fn metric_method_label(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "CONNECT" => "CONNECT",
        _ => "other",
    }
}

/// Prometheus HTTP 状态码标签静态映射:
/// 将标准 HTTP 状态码快速映射为 &'static str，完全消除热路径上的 itoa 格式化计算，
/// 并对非标状态码按区间归并降基数，防止指标维度膨胀。
pub(crate) fn metric_status_label(status: u16) -> &'static str {
    match status {
        100 => "100",
        101 => "101",
        200 => "200",
        201 => "201",
        202 => "202",
        204 => "204",
        206 => "206",
        301 => "301",
        302 => "302",
        304 => "304",
        307 => "307",
        308 => "308",
        400 => "400",
        401 => "401",
        403 => "403",
        404 => "404",
        405 => "405",
        408 => "408",
        409 => "409",
        410 => "410",
        411 => "411",
        412 => "412",
        413 => "413",
        414 => "414",
        415 => "415",
        416 => "416",
        422 => "422",
        429 => "429",
        499 => "499",
        500 => "500",
        501 => "501",
        502 => "502",
        503 => "503",
        504 => "504",
        505 => "505",
        other => match other {
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            500..=599 => "5xx",
            _ => "other",
        },
    }
}

/// 通过代理上下文的预绑定路由指标槽位记录请求计数，避免 MCP 控制面热路径
/// 每请求执行 Prometheus 标签哈希查找与全局锁竞争。
pub(crate) fn record_request_for_ctx(ctx: &crate::ProxyCtx, method: &str, status: u16) {
    let route = ctx.route_id();
    let metric_cache = ctx
        .matched_entry
        .as_ref()
        .map_or(&ctx.metrics.unmatched_metrics, |entry| {
            &entry.payload.metrics
        });
    metric_cache.record_request(&ctx.metrics, route, method, status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metric_method_label_standard_kept_other_bucketed() {
        assert_eq!(metric_method_label("GET"), "GET");
        assert_eq!(metric_method_label("POST"), "POST");
        assert_eq!(metric_method_label("CONNECT"), "CONNECT");
        assert_eq!(metric_method_label("FOOBAR"), "other");
        assert_eq!(metric_method_label("get"), "other");
        assert_eq!(metric_method_label(""), "other");
    }

    #[test]
    fn test_metric_status_label_standard_and_bucketed() {
        assert_eq!(metric_status_label(200), "200");
        assert_eq!(metric_status_label(204), "204");
        assert_eq!(metric_status_label(400), "400");
        assert_eq!(metric_status_label(404), "404");
        assert_eq!(metric_status_label(429), "429");
        assert_eq!(metric_status_label(500), "500");
        assert_eq!(metric_status_label(502), "502");
        assert_eq!(metric_status_label(299), "2xx");
        assert_eq!(metric_status_label(498), "4xx");
        assert_eq!(metric_status_label(599), "5xx");
        assert_eq!(metric_status_label(999), "other");
        assert_eq!(metric_status_label(0), "other");
    }
}
