//! MCP 协议基础常量与纯工具函数。
//!
//! 本模块下沉 MCP 协议中不依赖运行时的纯常量/类型/字符串函数,
//! 供 `galax-common`(配置层)与 `galax-mcp`(协议层)共享,使依赖方向归正为
//! `galax-mcp -> galax-common`(原先 galax-common 反向依赖 galax-mcp)。
//! 端点识别逻辑(`match_endpoint` 等)仍保留在 `galax-mcp::protocol`。

use serde::{Deserialize, Serialize};

/// MCP 端点统一前缀默认值。
pub const DEFAULT_PATH_PREFIX: &str = "/mcp-servers";

/// SSE 端点形态:合并(默认)或分离(兼容退路)。
///
/// 详见设计文档 §5.4。两种模式对 MCP 2024-11-05 规范均合规。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SseEndpointMode {
    /// 合并模式:GET 与 POST 共用 `/sse` 路径,靠 HTTP 方法区分。路径更少更简洁。
    #[default]
    Merged,
    /// 分离模式(退路):GET 走 `/sse`、POST 走 `/messages`,路径层面物理隔离,
    /// 用于规避部分客户端对 `/sse?session_id=` 的硬编码 Bug。
    Separated,
}

/// MCP 服务名保留字,禁止用作 `mcp_service.id`。
///
/// 避免与聚合入口 `/mcp-servers/sse`、`/mcp-servers/messages` 在路径上同构冲突。
pub const RESERVED_SERVICE_NAMES: &[&str] = &["sse", "messages"];

/// 从 MCP 服务 upstream 配置提取裸服务名(剥 `lb://`/`lbs://` 前缀,兼容裸名)。
///
/// 设计文档 §9.2 约定 `mcp_service.upstream` 使用 `lb://service` 形式(与普通路由一致),
/// 实际调 LB 时需剥前缀取服务名查 `services` 段。裸名(无前缀)也兼容,便于与
/// `services` 段键直配。
pub fn strip_upstream_prefix(upstream: &str) -> &str {
    upstream
        .strip_prefix("lb://")
        .or_else(|| upstream.strip_prefix("lbs://"))
        .unwrap_or(upstream)
}
