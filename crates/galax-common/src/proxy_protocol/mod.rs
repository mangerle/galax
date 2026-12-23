//! 零依赖 HAProxy PROXY protocol（v1 / v2）编解码与流式精确读取模块。
//!
//! # 设计原理（Why）
//! - 放在无 Pingora 依赖的 `galax-common` 中，使 L4 透传引擎、HTTPS `PreTlsProcess` 回调
//!   与单元测试共享完全一致的协议契约；
//! - [`read_proxy_protocol_exact`] 使用栈定长缓冲按协议边界精确读取（零堆分配），严禁使用
//!   大缓冲区一次性 `read()` 吞掉紧随其后的 TLS `ClientHello` 或业务首包字节；
//! - 严格限制 v1 行长（107 字节）与 v2 载荷上限（1024 字节，防止恶意超大 TLV 导致 OOM）。

use std::net::SocketAddr;

use galax_model::ProxyProtocolVersion;
use thiserror::Error;

mod reader;
mod v1;
mod v2;

#[cfg(test)]
mod tests;

pub use reader::read_proxy_protocol_exact;
pub use v1::{V1_MAX_LEN, V1_PREFIX, encode_v1};
pub use v2::{V2_HEADER_LEN, V2_MAX_PAYLOAD_LEN, V2_SIGNATURE, encode_v2};

/// 解析后的 PROXY protocol 头部语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyProtocolHeader {
    /// 携带上游负载均衡器透传的真实客户端与目的地址。
    Proxied { src: SocketAddr, dst: SocketAddr },
    /// `LOCAL` 或 `UNKNOWN` 命令（如健康检查），应保留底层 TCP 物理地址。
    Local,
}

/// 完整解析结果（含已消费字节数，便于切片剥离头部后保留后续业务载荷）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedProxyProtocol {
    pub header: ProxyProtocolHeader,
    pub consumed: usize,
}

/// 无阻塞切片解析状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseStatus {
    /// 已成功解析出完整头部并给出精确消费字节数。
    Complete(ParsedProxyProtocol),
    /// 当前字节不足，需继续读取更多数据。
    Incomplete,
}

/// PROXY protocol 解析与编码错误。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProxyProtocolError {
    #[error("读取 PROXY protocol 头部超时，超时上限: {timeout_ms}ms")]
    Timeout { timeout_ms: u64 },
    #[error("读取 PROXY protocol 头部时连接提前关闭")]
    UnexpectedEof,
    #[error("读取 PROXY protocol 头部失败: {message}")]
    Io { message: String },
    #[error("未识别的 PROXY protocol 头部签名")]
    InvalidSignature,
    #[error("PROXY protocol v1 头部超过最大长度 {max_len} 字节")]
    V1TooLong { max_len: usize },
    #[error("PROXY protocol v1 头部格式非法: {reason}")]
    InvalidV1 { reason: String },
    #[error("PROXY protocol v2 版本或命令字节非法: 0x{ver_cmd:02x}")]
    InvalidV2VersionOrCommand { ver_cmd: u8 },
    #[error("PROXY protocol v2 载荷长度非法: {len} 字节（上限 {max_len} 字节）")]
    V2PayloadTooLarge { len: usize, max_len: usize },
    #[error("PROXY protocol v2 地址族与载荷长度不匹配，fam=0x{fam:02x}，len={len}")]
    InvalidV2Payload { fam: u8, len: usize },
    #[error("PROXY protocol v2 TLV 结构非法: {reason}")]
    InvalidV2Tlv { reason: String },
    #[error("PROXY protocol v1 不支持混用 IPv4 与 IPv6 地址: src={src}, dst={dst}")]
    AddressFamilyMismatch { src: SocketAddr, dst: SocketAddr },
}

/// 从内存切片只读解析 PROXY protocol v1 或 v2 头部。
///
/// # Errors
/// 头部签名非法、长度超限、字段格式或 TLV 结构非法时返回对应错误变体。
pub fn parse_proxy_protocol(buf: &[u8]) -> Result<ParseStatus, ProxyProtocolError> {
    if buf.is_empty() {
        return Ok(ParseStatus::Incomplete);
    }
    if buf[0] == V2_SIGNATURE[0] {
        return v2::parse_v2(buf);
    }
    if buf[0] == V1_PREFIX[0] {
        return v1::parse_v1(buf);
    }
    Err(ProxyProtocolError::InvalidSignature)
}

/// 按指定版本编码 PROXY protocol 头部，供 L4 向上游透传真实客户端地址。
///
/// # Errors
/// 选择 v1 且 `src` / `dst` 地址族（规范化后）不一致时返回错误。
pub fn encode_proxy_protocol(
    version: ProxyProtocolVersion,
    src: SocketAddr,
    dst: SocketAddr,
) -> Result<Vec<u8>, ProxyProtocolError> {
    match version {
        ProxyProtocolVersion::V1 => encode_v1(src, dst),
        ProxyProtocolVersion::V2 => Ok(encode_v2(src, dst)),
    }
}
