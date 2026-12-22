//! 插件可见的核心请求元数据只读视图。

use std::fmt;
use std::net::IpAddr;
use std::time::Instant;

use galax_model::ServiceInstance;
use uuid::Uuid;

/// 请求 ID 的零分配只读视图：与核心惰性生成 `Uuid` 保持语义一致，避免对 `Generated(Uuid)` 退化为 `"-"`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RequestIdView<'a> {
    /// 尚未生成且请求未携带外部 `X-Request-Id`
    #[default]
    None,
    /// 网关核心惰性生成的 UUID v4
    Generated(Uuid),
    /// 客户端请求头传入的外部请求 ID
    External(&'a str),
}

impl fmt::Display for RequestIdView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("-"),
            Self::Generated(id) => write!(f, "{id}"),
            Self::External(id) => f.write_str(id),
        }
    }
}

/// 客户端 IP 的轻量 Display 包装器，避免访问日志为每个请求分配临时 String。
pub struct ClientIpDisplay<'a> {
    parsed: Option<IpAddr>,
    raw: Option<&'a str>,
}

impl<'a> ClientIpDisplay<'a> {
    /// 构造客户端 IP 展示包装器（解析失败时回退原始文本，`None` 显示为 `"-"`）。
    pub fn new(parsed: Option<IpAddr>, raw: Option<&'a str>) -> Self {
        Self { parsed, raw }
    }
}

impl std::fmt::Display for ClientIpDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ip) = self.parsed {
            write!(f, "{ip}")
        } else {
            f.write_str(self.raw.unwrap_or("-"))
        }
    }
}

/// 下游 mTLS 握手提取的客户端证书身份摘要（仅在 TLS 客户端携带证书或存在校验结果时分配于 `ColdCtx`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientCertInfo {
    /// 校验状态：`SUCCESS`、`NONE` 或 `FAILED:<原因>`。
    pub verify: String,
    /// 客户端证书 Subject DN（RFC 2253 风格）。
    pub subject_dn: String,
    /// 客户端证书 Issuer DN。
    pub issuer_dn: String,
    /// 客户端证书 SAN 列表（逗号分隔，仅提取 DNS/URI/Email/IP）。
    pub san: String,
    /// 客户端证书序列号（十六进制）。
    pub serial: String,
    /// 客户端证书 SHA-256 指纹（小写十六进制）。
    pub fingerprint_sha256: String,
}

/// 插件钩子可见的核心请求元数据只读视图。
///
/// # 设计原理（Why）
/// 路由、上游状态、客户端 IP 与请求时间戳由网关核心 `ProxyCtx` 拥有并更新，插件只能在
/// 钩子调用期间借用该只读视图读取。相比把核心元数据寄存到 `PluginCtx` 中再反向委托，
/// 视图模式保证核心状态单一归属，同时插件无需感知 Pingora 生命周期细节或克隆 `Arc`。
///
/// 视图结构本身由 Copy 字段组成，核心在每次调用插件流水线时在栈上构造并传入钩子，
/// 不产生额外堆分配与原子引用计数写。
#[derive(Clone, Copy)]
pub struct RequestCoreView<'a> {
    /// 当前命中路由 ID，未匹配时固定为 `"unmatched"`。
    pub route_id: &'a str,
    /// 预编译的逗号分隔插件名称列表（无插件路由时为 `None`）。
    pub plugin_names_header: Option<&'a str>,
    /// 请求进入网关的起始时刻。
    pub request_start: Option<Instant>,
    /// 上游请求体读取完成、即将发往上游的时刻。
    pub upstream_start: Option<Instant>,
    /// 上游响应状态码。
    pub upstream_status: Option<u16>,
    /// 当前选中的目标物理服务实例。
    pub target_instance: Option<&'a ServiceInstance>,
    /// 当前请求 ID 零分配只读视图（与核心日志语义完全一致）。
    pub request_id: RequestIdView<'a>,
    /// 路由目标是否为 WebSocket。
    pub is_websocket: bool,
    /// 路由内置 URI 改写前的原始路径。
    pub original_path: Option<&'a str>,
    /// TCP 直连对端 IP（不受代理头伪造影响）。
    pub direct_client_ip: Option<IpAddr>,
    /// 解析后的客户端 IP 地址。
    pub client_ip_addr: Option<IpAddr>,
    /// 非标准 IP 文本形式的客户端地址回落值。
    pub client_ip_raw: Option<&'a str>,
    /// 下游 mTLS 客户端证书信息（仅 TLS mTLS 会话存在时填充）。
    pub client_cert: Option<&'a ClientCertInfo>,
}

impl<'a> Default for RequestCoreView<'a> {
    fn default() -> Self {
        Self {
            route_id: "unmatched",
            plugin_names_header: None,
            request_start: None,
            upstream_start: None,
            upstream_status: None,
            target_instance: None,
            request_id: RequestIdView::None,
            is_websocket: false,
            original_path: None,
            direct_client_ip: None,
            client_ip_addr: None,
            client_ip_raw: None,
            client_cert: None,
        }
    }
}
