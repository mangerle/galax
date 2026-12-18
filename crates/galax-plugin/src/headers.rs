//! 编译期预解析的静态 HTTP 头名常量表。
//!
//! # 设计原理（Why）
//! `http::HeaderMap::get(&str)`、`insert_header(&str, _)` 与 `remove_header(&str)` 在运行期
//! 会调用 `HeaderName::from_bytes`，对每个字节执行合法性校验与 ASCII 小写折叠。在多插件
//! 串联的网关数据面热路径上，实测 `<HeaderName>::from_bytes` 曾进入 CPU Self-Time Top 30
//! （占 ~0.61% 总 CPU）。
//!
//! 将全工程数据面共享的自定义非标准 HTTP 头统一收敛为 `HeaderName::from_static` 编译期常量
//! （标准头直接使用 `http::header::*`），彻底消除热路径头名解析与小写转换开销，并确保各模块
//! 头名拼写口径唯一。

use http::header::HeaderName;

/// 链路追踪请求 ID 头名。
pub const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
/// 备选链路追踪 ID 头名。
pub const X_TRACE_ID: HeaderName = HeaderName::from_static("x-trace-id");
/// 代理转发链客户端 IP 头名。
pub const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
/// 代理透传真实客户端 IP 头名。
pub const X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");
/// API 签名请求体摘要头名。
pub const X_BODY_SHA256: HeaderName = HeaderName::from_static("x-body-sha256");
/// API 签名 AppKey 请求头名。
pub const X_APP_KEY: HeaderName = HeaderName::from_static("x-app-key");
/// API 签名值请求头名。
pub const X_SIGNATURE: HeaderName = HeaderName::from_static("x-signature");
/// API 签名时间戳请求头名。
pub const X_TIMESTAMP: HeaderName = HeaderName::from_static("x-timestamp");
/// 响应缓存命中状态头名。
pub const X_CACHE: HeaderName = HeaderName::from_static("x-cache");

/// 调试头：请求处理耗时（毫秒）。
pub const X_DEBUG_DURATION_MS: HeaderName = HeaderName::from_static("x-debug-duration-ms");
/// 调试头：命中的路由 ID。
pub const X_DEBUG_ROUTE_ID: HeaderName = HeaderName::from_static("x-debug-route-id");
/// 调试头：执行的插件链列表。
pub const X_DEBUG_PLUGINS: HeaderName = HeaderName::from_static("x-debug-plugins");
/// 调试头：处理请求的网关节点名。
pub const X_DEBUG_NODE: HeaderName = HeaderName::from_static("x-debug-node");
/// 调试头：选中的上游实例地址。
pub const X_DEBUG_UPSTREAM: HeaderName = HeaderName::from_static("x-debug-upstream");

/// gRPC 响应状态码头名。
pub const GRPC_STATUS: HeaderName = HeaderName::from_static("grpc-status");
/// gRPC 响应错误描述头名。
pub const GRPC_MESSAGE: HeaderName = HeaderName::from_static("grpc-message");
/// gRPC 请求超时头名。
pub const GRPC_TIMEOUT: HeaderName = HeaderName::from_static("grpc-timeout");
