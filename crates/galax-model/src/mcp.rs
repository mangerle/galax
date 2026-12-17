//! MCP 协议基础常量与纯工具函数。
//!
//! 本模块下沉 MCP 协议中不依赖运行时的纯常量/类型/字符串函数,
//! 供 `galax-model`(配置契约层)与 `galax-mcp`(协议层)共享,使依赖方向归正为
//! `galax-mcp -> galax-model`(原先公共层反向依赖 galax-mcp)。
//! 端点识别逻辑(`match_endpoint` 等)仍保留在 `galax-mcp::protocol`。

use serde::{Deserialize, Serialize};

use crate::upstream::{UpstreamProtocol, UpstreamTarget};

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

/// 解析后的 MCP 上游目标。
///
/// # 设计原理（Why）
/// 将 `lb://` / `lbs://` / `lb:h2://` 等服务发现前缀与裸服务名的解析收敛到领域模型层单一入口，
/// 消除配置校验、MCP 快照构建与数据面选点三处各自解析导致的语义分裂。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpUpstreamTarget {
    /// 负载均衡服务（当显式带有 `lb*://` 前缀时，`tls` 与 `protocol` 为 `Some`）。
    LoadBalance {
        service_name: String,
        tls: Option<bool>,
        protocol: Option<UpstreamProtocol>,
    },
    /// 非法的直连上游地址（MCP 工具后端仅支持负载均衡服务）。
    InvalidDirect,
    /// 非法的 `mcp://` 自引用。
    InvalidMcpScheme,
}

/// 统一解析 MCP `upstream` 配置字符串（支持全部 `lb*://` 前缀与裸服务名）。
pub fn parse_mcp_upstream(raw_upstream: &str) -> McpUpstreamTarget {
    match UpstreamTarget::parse(raw_upstream) {
        UpstreamTarget::LoadBalance {
            service_name,
            is_tls,
            protocol,
        } => McpUpstreamTarget::LoadBalance {
            service_name,
            tls: Some(is_tls),
            protocol: Some(protocol),
        },
        UpstreamTarget::Direct { .. } if !raw_upstream.contains("://") => {
            McpUpstreamTarget::LoadBalance {
                service_name: raw_upstream.to_string(),
                tls: None,
                protocol: None,
            }
        }
        UpstreamTarget::Direct { .. } | UpstreamTarget::Static { .. } => {
            McpUpstreamTarget::InvalidDirect
        }
        UpstreamTarget::Mcp => McpUpstreamTarget::InvalidMcpScheme,
    }
}

/// 从 MCP 服务 upstream 配置提取裸服务名（剥离所有 `lb*://` 前缀，兼容裸名）。
pub fn strip_upstream_prefix(upstream: &str) -> &str {
    for prefix in [
        "lb:ws://",
        "lb:wss://",
        "lb:h2c://",
        "lb:h2://",
        "lb://",
        "lbs://",
    ] {
        if let Some(rest) = upstream.strip_prefix(prefix) {
            return rest;
        }
    }
    upstream
}
