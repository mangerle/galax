use serde::{Deserialize, Serialize};

/// 统一上游协议类型，数据面、控制台和 YAML 配置共享
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamProtocol {
    /// 常规 HTTP/1.1 协议 (序列化为 "http"，反序列化时通过别名支持 "http1")
    #[default]
    #[serde(rename = "http", alias = "http1")]
    Http,
    /// 高性能 HTTP/2 协议 (序列化为 "h2"，反序列化时通过别名支持 "http2")
    #[serde(rename = "h2", alias = "http2")]
    Http2,
    /// WebSocket 协议 (序列化为 "websocket", 反序列化时通过别名支持 "ws")
    #[serde(rename = "websocket", alias = "ws")]
    WebSocket,
}

/// 目标后端服务类型及协议配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamTarget {
    /// 负载均衡模式
    LoadBalance {
        service_name: String,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
    /// 静态主机直连模式
    Direct {
        host: String,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
    /// MCP 协议层:请求由 galax-mcp 处理(控制面短路或数据面转发)。
    ///
    /// 不代表真实上游--`upstream_peer` 时从 `ctx.mcp.upstream_service` 取真实 LB 服务名。
    /// 由 `merge_routes` 将 `mcp_services` 展开为 catch-all 路由时构造,uri 以 `mcp://` 标记。
    Mcp,
    /// 静态资源站点：请求由网关本地文件服务执行器直接响应，不经过网络上游。
    ///
    /// `site_id` 引用 `RuntimeConfig.static_sites` 中声明的站点，uri 形如 `static://web`。
    Static { site_id: String },
}

impl UpstreamTarget {
    /// 返回用于访问日志、指标与错误诊断的目标服务标识（零分配借用）。
    #[inline]
    pub fn target_label(&self) -> &str {
        match self {
            Self::LoadBalance { service_name, .. } => service_name.as_str(),
            Self::Direct { host, .. } => host.as_str(),
            Self::Mcp => "mcp",
            Self::Static { site_id } => site_id.as_str(),
        }
    }
}

struct TargetScheme {
    prefix: &'static str,
    is_lb: bool,
    is_tls: bool,
    protocol: UpstreamProtocol,
}

// 注意：故意不将 "http://" 加入此表，它是最终的 fallback 兜底--
// 任何不匹配已知前缀的 URI 都被视为普通 HTTP 直连，在 parse() 末尾处理。
// 若将其加入表中，parse() 的兜底分支将永远无法触发。
const SCHEMES: &[TargetScheme] = &[
    TargetScheme {
        prefix: "lb:ws://",
        is_lb: true,
        is_tls: false,
        protocol: UpstreamProtocol::WebSocket,
    },
    TargetScheme {
        prefix: "lb:wss://",
        is_lb: true,
        is_tls: true,
        protocol: UpstreamProtocol::WebSocket,
    },
    TargetScheme {
        prefix: "lb:h2c://",
        is_lb: true,
        is_tls: false,
        protocol: UpstreamProtocol::Http2,
    },
    TargetScheme {
        prefix: "lb:h2://",
        is_lb: true,
        is_tls: true,
        protocol: UpstreamProtocol::Http2,
    },
    TargetScheme {
        prefix: "lb://",
        is_lb: true,
        is_tls: false,
        protocol: UpstreamProtocol::Http,
    },
    TargetScheme {
        prefix: "lbs://",
        is_lb: true,
        is_tls: true,
        protocol: UpstreamProtocol::Http,
    },
    TargetScheme {
        prefix: "ws://",
        is_lb: false,
        is_tls: false,
        protocol: UpstreamProtocol::WebSocket,
    },
    TargetScheme {
        prefix: "wss://",
        is_lb: false,
        is_tls: true,
        protocol: UpstreamProtocol::WebSocket,
    },
    TargetScheme {
        prefix: "h2c://",
        is_lb: false,
        is_tls: false,
        protocol: UpstreamProtocol::Http2,
    },
    TargetScheme {
        prefix: "h2://",
        is_lb: false,
        is_tls: true,
        protocol: UpstreamProtocol::Http2,
    },
    TargetScheme {
        prefix: "https://",
        is_lb: false,
        is_tls: true,
        protocol: UpstreamProtocol::Http,
    },
];

impl UpstreamTarget {
    /// 从 URI 字符串解析目标类型、TLS 配置与协议类型
    pub fn parse(uri: &str) -> Self {
        // MCP 协议层标记,uri 形如 `mcp://`(由 merge_routes 展开 mcp_services 时构造)。
        // 不携带真实上游信息,service_name 在请求期从路径解析。
        if uri.strip_prefix("mcp://").is_some() {
            return Self::Mcp;
        }
        if let Some(site_id) = uri.strip_prefix("static://") {
            return Self::Static {
                site_id: site_id.to_string(),
            };
        }
        for scheme in SCHEMES {
            if let Some(rest) = uri.strip_prefix(scheme.prefix) {
                return if scheme.is_lb {
                    Self::LoadBalance {
                        service_name: rest.to_string(),
                        is_tls: scheme.is_tls,
                        protocol: scheme.protocol,
                    }
                } else {
                    Self::Direct {
                        host: rest.to_string(),
                        is_tls: scheme.is_tls,
                        protocol: scheme.protocol,
                    }
                };
            }
        }
        // 兜底为普通 http:// 直连
        let host = uri.strip_prefix("http://").unwrap_or(uri).to_string();
        Self::Direct {
            host,
            is_tls: false,
            protocol: UpstreamProtocol::Http,
        }
    }

    /// 将当前目标反向序列化为对应的 URI 前缀（例如 `"lb://"`）。
    pub fn to_uri_prefix(&self) -> &'static str {
        if matches!(self, Self::Mcp) {
            return "mcp://";
        }
        if matches!(self, Self::Static { .. }) {
            return "static://";
        }
        let (is_lb, protocol, is_tls) = match self {
            Self::LoadBalance {
                is_tls, protocol, ..
            } => (true, *protocol, *is_tls),
            Self::Direct {
                is_tls, protocol, ..
            } => (false, *protocol, *is_tls),
            Self::Mcp | Self::Static { .. } => {
                unreachable!("Mcp/Static 已在上方提前返回")
            }
        };
        for scheme in SCHEMES {
            if scheme.is_lb == is_lb && scheme.protocol == protocol && scheme.is_tls == is_tls {
                return scheme.prefix;
            }
        }
        if is_lb { "lb://" } else { "http://" }
    }

    /// 将当前目标完整序列化为 URI 字符串（例如 `"lb://orders"` 或 `"https://example.com"`）。
    pub fn to_uri(&self) -> String {
        match self {
            Self::Mcp => "mcp://".to_string(),
            Self::Static { site_id } => format!("{}{}", self.to_uri_prefix(), site_id),
            Self::LoadBalance { service_name, .. } => {
                format!("{}{}", self.to_uri_prefix(), service_name)
            }
            Self::Direct { host, .. } => format!("{}{}", self.to_uri_prefix(), host),
        }
    }

    /// 根据控制台协议字段与 TLS 标志构造完整目标 URI，统一协议前缀拼装逻辑。
    pub fn build_uri(
        is_lb: bool,
        target: &str,
        scheme: &str,
        is_tls: bool,
    ) -> Result<String, String> {
        let (protocol, effective_tls) = match scheme {
            "http" | "http1" | "https" => (
                UpstreamProtocol::Http,
                is_tls || scheme.eq_ignore_ascii_case("https"),
            ),
            "websocket" | "ws" | "wss" => (
                UpstreamProtocol::WebSocket,
                is_tls || scheme.eq_ignore_ascii_case("wss"),
            ),
            "h2" | "http2" | "h2c" => (
                UpstreamProtocol::Http2,
                if scheme.eq_ignore_ascii_case("h2c") {
                    false
                } else {
                    is_tls
                },
            ),
            other => return Err(format!("未知的协议类型: {other}")),
        };
        let upstream = if is_lb {
            Self::LoadBalance {
                service_name: target.to_string(),
                is_tls: effective_tls,
                protocol,
            }
        } else {
            Self::Direct {
                host: target.to_string(),
                is_tls: effective_tls,
                protocol,
            }
        };
        Ok(upstream.to_uri())
    }

    /// 获取上游协议类型
    pub fn protocol(&self) -> UpstreamProtocol {
        match self {
            Self::LoadBalance { protocol, .. } | Self::Direct { protocol, .. } => *protocol,
            Self::Mcp | Self::Static { .. } => UpstreamProtocol::Http,
        }
    }

    /// 获取是否为 TLS 加密模式
    pub fn is_tls(&self) -> bool {
        match self {
            Self::LoadBalance { is_tls, .. } | Self::Direct { is_tls, .. } => *is_tls,
            Self::Mcp | Self::Static { .. } => false,
        }
    }

    /// 获取是否为负载均衡服务自发现模式
    pub fn is_lb(&self) -> bool {
        matches!(self, Self::LoadBalance { .. })
    }

    /// 获取是否为 WebSocket 协议模式
    pub fn is_ws(&self) -> bool {
        self.protocol() == UpstreamProtocol::WebSocket
    }
}
