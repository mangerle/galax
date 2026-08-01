//! MCP 协议常量、JSON-RPC 方法名与端点路径识别。
//!
//! 端点识别遵循设计文档 §5:服务端同时支持 SSE 与 Streamable HTTP 两种传输,
//! 由客户端访问的 URL 路径决定走哪个,统一前缀(默认 `/mcp-servers`)。
//! 本模块提供 [`match_endpoint`] 将请求路径解析为 [`EndpointMatch`],
//! 供 `galax-core` 在 `request_filter` 阶段分流到对应的传输层处理器。

// 协议基础常量/类型下沉在 galax_common::mcp(使依赖方向归正为 galax-mcp -> galax-common),
// 此处 re-export 保持本 crate 公共 API 不变。
pub use galax_common::mcp::{DEFAULT_PATH_PREFIX, RESERVED_SERVICE_NAMES, SseEndpointMode};

/// JSON-RPC 方法名常量。
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const PING: &str = "ping";
    pub const TOOLS_LIST: &str = "tools/list";
    pub const TOOLS_CALL: &str = "tools/call";
    pub const NOTIFICATIONS_INITIALIZED: &str = "notifications/initialized";
    pub const NOTIFICATIONS_CANCELLED: &str = "notifications/cancelled";
    pub const NOTIFICATIONS_ROOTS_LIST_CHANGED: &str = "notifications/roots/list_changed";
    pub const COMPLETION_COMPLETE: &str = "completion/complete";
    pub const RESOURCES_LIST: &str = "resources/list";
    pub const RESOURCES_READ: &str = "resources/read";
    pub const PROMPTS_LIST: &str = "prompts/list";
    pub const PROMPTS_GET: &str = "prompts/get";
    pub const SAMPLING_CREATE_MESSAGE: &str = "sampling/createMessage";
}

/// 端点识别结果:由请求路径决定走哪个传输层处理器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointMatch {
    /// SSE 建连端点(GET)。`service_name` 为 `None` 表示聚合入口。
    Sse { service_name: Option<String> },
    /// SSE 消息端点(POST,仅分离模式)。`service_name` 为 `None` 表示聚合入口。
    Messages { service_name: Option<String> },
    /// Streamable HTTP 端点(POST 同步返回 / GET 建流)。`service_name` 为 `None` 表示聚合入口。
    StreamableHttp { service_name: Option<String> },
    /// 不匹配任何 MCP 端点。
    NoMatch,
}

/// 根据请求路径与配置的前缀识别 MCP 端点类型。
///
/// 约定:路径以 `prefix` 开头。剥去前缀后的剩余部分按段解析:
/// - 空 -> 聚合 Streamable HTTP 入口
/// - `sse` / `messages` -> 聚合 SSE / 消息入口(依赖 [`RESERVED_SERVICE_NAMES`] 保留字约束)
/// - `{name}` -> 单服务 Streamable HTTP 入口
/// - `{name}/sse` / `{name}/messages` -> 单服务 SSE / 消息入口
///
/// 其余路径返回 [`EndpointMatch::NoMatch`]。
pub fn match_endpoint(path: &str, prefix: &str) -> EndpointMatch {
    // 仅取 path 部分,去除 query
    let path = path.split('?').next().unwrap_or(path);

    // 剥去前缀,要求 path == prefix 或以 prefix + "/" 开头
    let tail = if path == prefix {
        ""
    } else if let Some(rest) = path.strip_prefix(prefix) {
        if prefix.ends_with('/') {
            // 前缀以 "/" 结尾(如 prefix="/")时,剥前缀后 rest 已无前导斜杠,
            // 直接作为剩余段解析,否则 /petstore 等路径全部退化返回 NoMatch
            rest
        } else {
            match rest.strip_prefix('/') {
                Some(t) => t,
                None => return EndpointMatch::NoMatch, // 前缀后非 '/',如 /mcp-servers-foo
            }
        }
    } else {
        return EndpointMatch::NoMatch;
    };

    let tail = tail.trim_end_matches('/');
    if tail.is_empty() {
        return EndpointMatch::StreamableHttp { service_name: None };
    }
    match tail {
        "sse" => EndpointMatch::Sse { service_name: None },
        "messages" => EndpointMatch::Messages { service_name: None },
        _ => match tail.split_once('/') {
            None => EndpointMatch::StreamableHttp {
                service_name: Some(tail.to_string()),
            },
            Some((name, "sse")) => EndpointMatch::Sse {
                service_name: Some(name.to_string()),
            },
            Some((name, "messages")) => EndpointMatch::Messages {
                service_name: Some(name.to_string()),
            },
            _ => EndpointMatch::NoMatch,
        },
    }
}

/// 支持服务配置的自定义 base_path 匹配规则，匹配失败则降级到默认前缀规则 (问题 13)
pub fn match_endpoint_custom(
    path: &str,
    prefix: &str,
    custom_paths: &[(String, Option<String>)],
) -> EndpointMatch {
    // 去除 query 部分
    let path = path.split('?').next().unwrap_or(path).trim_end_matches('/');

    for (id, base_path) in custom_paths {
        if let Some(bp) = base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if bp_trimmed.is_empty() {
                continue;
            }
            if path == bp_trimmed {
                return EndpointMatch::StreamableHttp {
                    service_name: Some(id.clone()),
                };
            }
            if path == format!("{bp_trimmed}/sse") {
                return EndpointMatch::Sse {
                    service_name: Some(id.clone()),
                };
            }
            if path == format!("{bp_trimmed}/messages") {
                return EndpointMatch::Messages {
                    service_name: Some(id.clone()),
                };
            }
        }
    }

    // 降级回默认的前缀匹配
    match_endpoint(path, prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "/mcp-servers";

    #[test]
    fn aggregate_streamable() {
        assert_eq!(
            match_endpoint("/mcp-servers", PREFIX),
            EndpointMatch::StreamableHttp { service_name: None }
        );
        assert_eq!(
            match_endpoint("/mcp-servers/", PREFIX),
            EndpointMatch::StreamableHttp { service_name: None }
        );
    }

    #[test]
    fn aggregate_sse() {
        assert_eq!(
            match_endpoint("/mcp-servers/sse", PREFIX),
            EndpointMatch::Sse { service_name: None }
        );
    }

    #[test]
    fn single_streamable() {
        assert_eq!(
            match_endpoint("/mcp-servers/petstore", PREFIX),
            EndpointMatch::StreamableHttp {
                service_name: Some("petstore".into()),
            }
        );
    }

    #[test]
    fn single_sse() {
        assert_eq!(
            match_endpoint("/mcp-servers/petstore/sse", PREFIX),
            EndpointMatch::Sse {
                service_name: Some("petstore".into()),
            }
        );
    }

    #[test]
    fn single_messages() {
        assert_eq!(
            match_endpoint("/mcp-servers/petstore/messages", PREFIX),
            EndpointMatch::Messages {
                service_name: Some("petstore".into()),
            }
        );
    }

    #[test]
    fn no_match_for_lookalike() {
        // /mcp-servers-foo 不应被识别为 MCP 端点
        assert_eq!(
            match_endpoint("/mcp-servers-foo", PREFIX),
            EndpointMatch::NoMatch
        );
        assert_eq!(
            match_endpoint("/other/path", PREFIX),
            EndpointMatch::NoMatch
        );
    }

    #[test]
    fn root_prefix_behaves_as_aggregate_entry() {
        // 回归:prefix="/" 时剥前缀后 rest 无前导斜杠,旧实现全部返回
        // NoMatch;现在 "/petstore" 应识别为单服务入口,而非退化失效
        assert_eq!(
            match_endpoint("/", "/"),
            EndpointMatch::StreamableHttp { service_name: None }
        );
        assert_eq!(
            match_endpoint("/petstore", "/"),
            EndpointMatch::StreamableHttp {
                service_name: Some("petstore".into()),
            }
        );
        assert_eq!(
            match_endpoint("/petstore/sse", "/"),
            EndpointMatch::Sse {
                service_name: Some("petstore".into()),
            }
        );
        assert_eq!(
            match_endpoint("/sse", "/"),
            EndpointMatch::Sse { service_name: None }
        );
    }

    #[test]
    fn strips_query() {
        assert_eq!(
            match_endpoint("/mcp-servers/petstore/sse?session_id=abc", PREFIX),
            EndpointMatch::Sse {
                service_name: Some("petstore".into()),
            }
        );
    }

    #[test]
    fn custom_base_path_matching() {
        let custom_paths = vec![
            ("petstore".to_string(), Some("/my-petstore".to_string())),
            ("weather".to_string(), None),
        ];

        assert_eq!(
            match_endpoint_custom("/my-petstore", PREFIX, &custom_paths),
            EndpointMatch::StreamableHttp {
                service_name: Some("petstore".into()),
            }
        );
        assert_eq!(
            match_endpoint_custom("/my-petstore/sse", PREFIX, &custom_paths),
            EndpointMatch::Sse {
                service_name: Some("petstore".into()),
            }
        );
        assert_eq!(
            match_endpoint_custom("/my-petstore/messages", PREFIX, &custom_paths),
            EndpointMatch::Messages {
                service_name: Some("petstore".into()),
            }
        );

        assert_eq!(
            match_endpoint_custom("/mcp-servers/weather", PREFIX, &custom_paths),
            EndpointMatch::StreamableHttp {
                service_name: Some("weather".into()),
            }
        );
        assert_eq!(
            match_endpoint_custom("/mcp-servers/weather/sse", PREFIX, &custom_paths),
            EndpointMatch::Sse {
                service_name: Some("weather".into()),
            }
        );

        assert_eq!(
            match_endpoint_custom("/mcp-servers/petstore", PREFIX, &custom_paths),
            EndpointMatch::StreamableHttp {
                service_name: Some("petstore".into()),
            }
        );

        assert_eq!(
            match_endpoint_custom("/my-petstore-invalid", PREFIX, &custom_paths),
            EndpointMatch::NoMatch
        );
    }
}
