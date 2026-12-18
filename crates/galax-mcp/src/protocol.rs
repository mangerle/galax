//! MCP 协议常量、JSON-RPC 方法名与端点路径识别。
//!
//! 端点识别遵循设计文档 §5:服务端同时支持 SSE 与 Streamable HTTP 两种传输,
//! 由客户端访问的 URL 路径决定走哪个,统一前缀(默认 `/mcp-servers`)。
//! 本模块提供 [`match_endpoint`] 将请求路径解析为 [`EndpointMatch`],
//! 供 `galax-core` 在 `request_filter` 阶段分流到对应的传输层处理器。

// 协议基础常量/类型下沉在 galax_model::mcp(使依赖方向归正为 galax-mcp -> galax-model),
// 此处 re-export 保持本 crate 公共 API 不变。
pub use galax_model::mcp::{DEFAULT_PATH_PREFIX, RESERVED_SERVICE_NAMES, SseEndpointMode};

/// JSON-RPC 方法名常量。
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const SERVER_DISCOVER: &str = "server/discover";
    pub const PING: &str = "ping";
    pub const TOOLS_LIST: &str = "tools/list";
    pub const TOOLS_CALL: &str = "tools/call";
    pub const NOTIFICATIONS_INITIALIZED: &str = "notifications/initialized";
    pub const NOTIFICATIONS_CANCELLED: &str = "notifications/cancelled";
    pub const NOTIFICATIONS_ROOTS_LIST_CHANGED: &str = "notifications/roots/list_changed";
    pub const COMPLETION_COMPLETE: &str = "completion/complete";
    pub const RESOURCES_LIST: &str = "resources/list";
    pub const RESOURCES_READ: &str = "resources/read";
    pub const RESOURCES_SUBSCRIBE: &str = "resources/subscribe";
    pub const RESOURCES_UNSUBSCRIBE: &str = "resources/unsubscribe";
    pub const PROMPTS_LIST: &str = "prompts/list";
    pub const PROMPTS_GET: &str = "prompts/get";
    pub const SAMPLING_CREATE_MESSAGE: &str = "sampling/createMessage";
    pub const LOGGING_SET_LEVEL: &str = "logging/setLevel";
}

/// 协议层维护的已知 JSON-RPC 方法白名单（供指标标签降基数等逻辑统一复用，防止跨 crate 漂移）。
pub const KNOWN_JSONRPC_METHODS: &[&str] = &[
    method::INITIALIZE,
    method::SERVER_DISCOVER,
    method::NOTIFICATIONS_INITIALIZED,
    method::NOTIFICATIONS_CANCELLED,
    method::NOTIFICATIONS_ROOTS_LIST_CHANGED,
    method::PING,
    method::TOOLS_LIST,
    method::TOOLS_CALL,
    method::RESOURCES_LIST,
    method::RESOURCES_READ,
    method::RESOURCES_SUBSCRIBE,
    method::RESOURCES_UNSUBSCRIBE,
    method::PROMPTS_LIST,
    method::PROMPTS_GET,
    method::COMPLETION_COMPLETE,
    method::SAMPLING_CREATE_MESSAGE,
    method::LOGGING_SET_LEVEL,
];

/// 判断 JSON-RPC 方法名是否在协议白名单中。
#[inline]
pub fn is_known_method(method_name: &str) -> bool {
    KNOWN_JSONRPC_METHODS.contains(&method_name)
}

/// 返回协议白名单方法的静态标签切片；未知方法返回 `None`，供指标标签零分配复用。
#[inline]
pub fn known_method_label(method_name: &str) -> Option<&'static str> {
    KNOWN_JSONRPC_METHODS
        .iter()
        .copied()
        .find(|candidate| *candidate == method_name)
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

/// 预计算的 MCP 服务自定义路径表项:base_path 及其派生端点路径在构建期
/// 一次算好,请求匹配时零分配(旧实现逐请求对每个 base_path format! 拼接
/// `/sse`、`/messages` 派生路径)。由 `galax-core` 构建 [`GatewayState`] 时
/// 填充,本模块保持纯协议层,不依赖配置模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCustomPath {
    /// 服务 id(命中时回填到 [`EndpointMatch`] 的 service_name)。
    pub id: String,
    /// 服务自定义 base_path(已 trim 尾斜杠,非空)。
    pub base_path: String,
    /// 派生 SSE 端点路径 `{base_path}/sse`。
    pub sse_path: String,
    /// 派生 messages 端点路径 `{base_path}/messages`。
    pub messages_path: String,
}

/// 支持服务配置的自定义 base_path 匹配规则，匹配失败则降级到默认前缀规则 (问题 13)
///
/// `custom_paths` 为构建期预计算表(见 [`McpCustomPath`]),匹配过程只做
/// 字符串比较,无任何派生路径分配。
pub fn match_endpoint_custom(
    path: &str,
    prefix: &str,
    custom_paths: &[McpCustomPath],
) -> EndpointMatch {
    // 去除 query 部分
    let path = path.split('?').next().unwrap_or(path).trim_end_matches('/');

    for p in custom_paths {
        if path == p.base_path {
            return EndpointMatch::StreamableHttp {
                service_name: Some(p.id.clone()),
            };
        }
        if path == p.sse_path {
            return EndpointMatch::Sse {
                service_name: Some(p.id.clone()),
            };
        }
        if path == p.messages_path {
            return EndpointMatch::Messages {
                service_name: Some(p.id.clone()),
            };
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
        // weather 无自定义 base_path:不进预计算表,走默认前缀匹配降级
        let custom_paths = vec![McpCustomPath {
            id: "petstore".to_string(),
            base_path: "/my-petstore".to_string(),
            sse_path: "/my-petstore/sse".to_string(),
            messages_path: "/my-petstore/messages".to_string(),
        }];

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
