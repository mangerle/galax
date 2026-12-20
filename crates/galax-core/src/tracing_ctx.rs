//! W3C Trace Context Level 1 (`traceparent` / `tracestate`) 解析、生成与透传原语。
//!
//! # 设计原理（Why）
//! 仅依赖标准库与工作区已有的 `rand` 实现零额外依赖的 W3C `traceparent` 协议：
//! - 入口阶段校验并继承上游 `traceparent`（ParentBased 采样），缺失或非法时生成新链路；
//! - 十六进制编码使用查表直接写入定长栈数组 [`HexArray`]，请求头透传、访问日志与 MCP 审计全程零堆分配；
//! - 兼容 W3C Trace Context Level 1 未来版本扩展尾部字段规则。

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngExt;

/// W3C `traceparent` 标准请求头名（小写静态切片）。
pub(crate) const TRACEPARENT_HEADER: &str = "traceparent";
/// W3C `tracestate` 标准请求头名（小写静态切片）。
pub(crate) const TRACESTATE_HEADER: &str = "tracestate";

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// 栈上定长 ASCII 十六进制缓冲区，供 `trace_id`（32B）、`span_id`（16B）与 `traceparent`（55B）零堆分配展示。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct HexArray<const N: usize> {
    buf: [u8; N],
}

impl<const N: usize> HexArray<N> {
    /// 借用为 UTF-8 字符串切片（内部字节恒为纯 ASCII 十六进制字符与 `-`）。
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf).unwrap_or("-")
    }
}

impl<const N: usize> fmt::Display for HexArray<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<const N: usize> fmt::Debug for HexArray<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 单次请求的分布式链路追踪上下文（内联固定字节数组，开启追踪时不触发 `ColdCtx` 堆分配）。
#[derive(Debug, Clone)]
pub(crate) struct TraceContext {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    parent_span_id: Option<[u8; 8]>,
    sampled: bool,
    tracestate: Option<Box<str>>,
    start_time_unix_nano: u64,
}

impl TraceContext {
    /// 从入站请求头提取 W3C `traceparent` / `tracestate` 并创建网关当前 Span 上下文。
    pub(crate) fn extract_or_start(
        traceparent: Option<&str>,
        tracestate: Option<&str>,
        sample_ratio: f64,
    ) -> Self {
        let start_time_unix_nano = current_unix_nanos();
        let span_id = generate_nonzero_bytes::<8>();
        if let Some((trace_id, parent_span_id, sampled)) = traceparent.and_then(parse_traceparent) {
            return Self {
                trace_id,
                span_id,
                parent_span_id: Some(parent_span_id),
                sampled,
                tracestate: tracestate
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Box::<str>::from),
                start_time_unix_nano,
            };
        }
        let trace_id = generate_nonzero_bytes::<16>();
        let sampled = should_sample(sample_ratio);
        Self {
            trace_id,
            span_id,
            parent_span_id: None,
            sampled,
            tracestate: None,
            start_time_unix_nano,
        }
    }

    /// 是否被采样（仅采样请求上报至 OTLP 后端）。
    #[inline]
    pub(crate) fn is_sampled(&self) -> bool {
        self.sampled
    }

    /// 返回请求进入时的 Unix 纳秒时间戳。
    #[inline]
    pub(crate) fn start_time_unix_nano(&self) -> u64 {
        self.start_time_unix_nano
    }

    /// 返回透传的 `tracestate` 原文（若存在）。
    #[inline]
    pub(crate) fn tracestate(&self) -> Option<&str> {
        self.tracestate.as_deref()
    }

    /// 返回原始 16 字节 `trace_id`。
    #[inline]
    pub(crate) fn trace_id_bytes(&self) -> [u8; 16] {
        self.trace_id
    }

    /// 返回原始 8 字节 `span_id`。
    #[inline]
    pub(crate) fn span_id_bytes(&self) -> [u8; 8] {
        self.span_id
    }

    /// 返回原始 8 字节 `parent_span_id`（根 Span 返回 `None`）。
    #[inline]
    pub(crate) fn parent_span_id_bytes(&self) -> Option<[u8; 8]> {
        self.parent_span_id
    }

    /// 在栈上零堆分配格式化 32 位小写十六进制 `trace_id`。
    #[inline]
    pub(crate) fn trace_id_hex(&self) -> HexArray<32> {
        encode_hex_array::<16, 32>(&self.trace_id)
    }

    /// 在栈上零堆分配格式化 16 位小写十六进制 `span_id`。
    #[inline]
    pub(crate) fn span_id_hex(&self) -> HexArray<16> {
        encode_hex_array::<8, 16>(&self.span_id)
    }

    /// 在栈上零堆分配格式化发往上游的 W3C `traceparent` 头值（`00-<trace_id>-<span_id>-<flags>`）。
    #[inline]
    pub(crate) fn format_traceparent(&self) -> HexArray<55> {
        let mut buf = [0u8; 55];
        buf[0] = b'0';
        buf[1] = b'0';
        buf[2] = b'-';
        write_hex_slice(&mut buf[3..35], &self.trace_id);
        buf[35] = b'-';
        write_hex_slice(&mut buf[36..52], &self.span_id);
        buf[52] = b'-';
        buf[53] = b'0';
        buf[54] = if self.sampled { b'1' } else { b'0' };
        HexArray { buf }
    }
}

/// 将定长字节数组在栈上查表编码为小写十六进制字符数组（零堆分配）。
#[inline]
pub(crate) fn encode_hex_array<const IN: usize, const OUT: usize>(
    bytes: &[u8; IN],
) -> HexArray<OUT> {
    debug_assert_eq!(IN * 2, OUT);
    let mut buf = [0u8; OUT];
    write_hex_slice(&mut buf, bytes);
    HexArray { buf }
}

#[inline]
fn write_hex_slice(dst: &mut [u8], src: &[u8]) {
    for (idx, &b) in src.iter().enumerate() {
        dst[idx * 2] = HEX_LOWER[(b >> 4) as usize];
        dst[idx * 2 + 1] = HEX_LOWER[(b & 0x0f) as usize];
    }
}

/// 按 W3C Trace Context Level 1 规范解析 `traceparent` 请求头。
///
/// 格式：`version(2hex)-trace_id(32hex)-parent_id(16hex)-flags(2hex)`，拒绝 `version=ff`
/// 及全零 `trace_id`/`parent_id`；对 `version != "00"` 按规范允许前向扩展尾部字段。
pub(crate) fn parse_traceparent(raw: &str) -> Option<([u8; 16], [u8; 8], bool)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let version = parts.next()?;
    let trace_hex = parts.next()?;
    let parent_hex = parts.next()?;
    let flags_hex = parts.next()?;
    if version.len() != 2 || version == "ff" || !is_lower_hex(version) {
        return None;
    }
    // W3C Trace Context Level 1: version 00 严格仅包含 4 段；更高版本允许附加扩展尾部字段
    if version == "00" && parts.next().is_some() {
        return None;
    }
    let trace_id: [u8; 16] = decode_lower_hex(trace_hex)?;
    if trace_id.iter().all(|&b| b == 0) {
        return None;
    }
    let parent_id: [u8; 8] = decode_lower_hex(parent_hex)?;
    if parent_id.iter().all(|&b| b == 0) {
        return None;
    }
    let flags: [u8; 1] = decode_lower_hex(flags_hex)?;
    Some((trace_id, parent_id, (flags[0] & 0x01) != 0))
}

/// 返回当前系统时间的 Unix 纳秒时间戳。
#[inline]
pub(crate) fn current_unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn should_sample(sample_ratio: f64) -> bool {
    if sample_ratio <= 0.0 {
        return false;
    }
    if sample_ratio >= 1.0 {
        return true;
    }
    let mut rng = rand::rng();
    rng.random::<f64>() < sample_ratio
}

fn generate_nonzero_bytes<const N: usize>() -> [u8; N] {
    let mut rng = rand::rng();
    let mut bytes = [0u8; N];
    loop {
        rng.fill(&mut bytes);
        if bytes.iter().any(|&b| b != 0) {
            return bytes;
        }
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_lower_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !is_lower_hex(s) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; N];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[idx * 2])?;
        let lo = hex_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_and_invalid_traceparent() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let (trace_id, parent_id, sampled) =
            parse_traceparent(valid).expect("合法 traceparent 应解析成功");
        assert_eq!(
            encode_hex_array::<16, 32>(&trace_id).as_str(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(
            encode_hex_array::<8, 16>(&parent_id).as_str(),
            "00f067aa0ba902b7"
        );
        assert!(sampled);

        // W3C 未来版本（非 00 / ff）允许携带扩展尾部字段
        assert!(
            parse_traceparent("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-ext")
                .is_some(),
            "未来版本 traceparent 应前向兼容扩展字段"
        );
        // version=00 严格拒绝额外字段
        assert!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-ext")
                .is_none()
        );

        // 全零 trace_id、全零 parent_id、version=ff 与大写字母均应拒绝
        assert!(
            parse_traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none()
        );
        assert!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01").is_none()
        );
        assert!(
            parse_traceparent("ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_none()
        );
        assert!(
            parse_traceparent("00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01").is_none()
        );
    }

    #[test]
    fn extract_preserves_trace_id_and_generates_child_span() {
        let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let ctx =
            TraceContext::extract_or_start(Some(incoming), Some("rojo=00f067aa0ba902b7"), 0.0);
        assert_eq!(
            ctx.trace_id_hex().as_str(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(
            ctx.parent_span_id_bytes()
                .map(|b| encode_hex_array::<8, 16>(&b))
                .as_ref()
                .map(HexArray::as_str),
            Some("00f067aa0ba902b7")
        );
        assert_ne!(ctx.span_id_hex().as_str(), "00f067aa0ba902b7");
        assert!(ctx.is_sampled(), "ParentBased 应继承父级 sampled=1");
        assert_eq!(ctx.tracestate(), Some("rojo=00f067aa0ba902b7"));
        let outgoing = ctx.format_traceparent();
        assert!(
            outgoing
                .as_str()
                .starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-")
        );
        assert!(outgoing.as_str().ends_with("-01"));
    }

    #[test]
    fn root_span_respects_sample_ratio_bounds() {
        let unsampled = TraceContext::extract_or_start(None, None, 0.0);
        assert!(!unsampled.is_sampled());
        assert!(unsampled.parent_span_id_bytes().is_none());

        let sampled = TraceContext::extract_or_start(None, None, 1.0);
        assert!(sampled.is_sampled());
        assert_eq!(sampled.trace_id_hex().as_str().len(), 32);
        assert_eq!(sampled.span_id_hex().as_str().len(), 16);
    }
}
