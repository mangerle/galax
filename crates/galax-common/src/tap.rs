//! 实时流量透视（`galaxctl tap`）共享事件模型与过滤契约。
//!
//! 放置在无 Pingora 依赖的 `galax-common` 中，使数据面、运维 SSE 接口与独立 CLI
//! 共享完全一致的序列化契约。

use serde::{Deserialize, Serialize};

/// 单个插件在某生命周期阶段的微秒级执行耗时。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TapPluginTiming {
    /// 插件名称（如 `"Jwt"`、`"RateLimit"`、`"ExtAuthz"`）。
    pub name: String,
    /// 执行阶段（如 `"request_filter"`、`"response_filter"`）。
    pub phase: String,
    /// 本次执行耗时（微秒）。
    pub duration_us: u64,
}

/// 单笔请求完成后通过 Tap 广播的脱敏诊断事件（含微秒级耗时瀑布）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TapEvent {
    /// 事件产生时间戳（Unix 毫秒）。
    pub timestamp_ms: u64,
    /// 链路请求 ID。
    pub request_id: String,
    /// HTTP 方法。
    pub method: String,
    /// 经脱敏策略处理后的请求 URI。
    pub uri: String,
    /// 请求 Host。
    pub host: String,
    /// 客户端 IP。
    pub client_ip: String,
    /// 命中的路由 ID（未命中时为 `"-"`）。
    pub route_id: String,
    /// 目标上游服务名（无上游时为空串）。
    pub upstream_service: String,
    /// 实际转发的上游节点 `ip:port`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_peer: Option<String>,
    /// 最终返回给客户端的 HTTP 状态码。
    pub status: u16,
    /// 若被插件短路，记录对应插件名。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_circuit_plugin: Option<String>,
    /// 路由匹配耗时（微秒）。
    pub route_match_us: u64,
    /// 各插件微秒级耗时明细（按执行顺序排列）。
    pub plugins: Vec<TapPluginTiming>,
    /// 上游建连耗时（微秒，复用连接或本地短路时为 `None`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_connect_us: Option<u64>,
    /// 上游首字节响应耗时 TTFB（微秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_ttfb_us: Option<u64>,
    /// 端到端总耗时（微秒）。
    pub total_us: u64,
    /// 经敏感头脱敏后的请求头列表。
    pub request_headers: Vec<(String, String)>,
}

/// 服务端 SSE 订阅过滤条件（通过 `/internal/tap` 查询参数传入）。
#[derive(Debug, Clone, Default)]
pub struct TapFilter {
    pub route: Option<String>,
    pub method: Option<String>,
    pub status_min: Option<u16>,
    pub header_name: Option<String>,
    pub header_value: Option<String>,
}

impl TapFilter {
    /// 判断一条 [`TapEvent`] 是否满足全部过滤条件。
    pub fn matches(&self, event: &TapEvent) -> bool {
        if let Some(route) = self.route.as_deref()
            && event.route_id != route
        {
            return false;
        }
        if let Some(method) = self.method.as_deref()
            && !event.method.eq_ignore_ascii_case(method)
        {
            return false;
        }
        if let Some(min_status) = self.status_min
            && event.status < min_status
        {
            return false;
        }
        if let Some(h_name) = self.header_name.as_deref() {
            let matched_header = event.request_headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case(h_name)
                    && self
                        .header_value
                        .as_deref()
                        .is_none_or(|expected| v.contains(expected))
            });
            if !matched_header {
                return false;
            }
        }
        true
    }
}

/// 判断请求头是否属于敏感认证凭据头（Tap 输出时自动脱敏）。
#[inline]
pub fn is_tap_sensitive_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
            | "x-galax-node-token"
    )
}
