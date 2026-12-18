use galax_model::url_util::{hex_val, percent_decode_bytes_into};
use regex::bytes::{Regex, RegexBuilder};

use super::WafRule;

/// 多轮 URL 解码检测最大轮数：覆盖常见双重/三重编码绕过，同时防止大请求体陷入 CPU 放大。
const MAX_DECODE_ROUNDS: usize = 3;

const GATE_SQLI: u8 = 1 << 0;
const GATE_XSS: u8 = 1 << 1;
const GATE_PATH: u8 = 1 << 2;
const GATE_CMD: u8 = 1 << 3;
const GATE_PROTO: u8 = 1 << 4;

/// 请求输入解码与规范化策略，按协议字段与 `Content-Type` 精确区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecodeMode {
    /// 仅解码合法 `%XX`，保留 `+`（URI 路径、请求头与显式 `text/plain`、`xml` 等非表单正文）。
    PercentOnly,
    /// 解码 `%XX` 与 `+`（Query 参数、`application/x-www-form-urlencoded` 或未标注类型的兼容正文）。
    FormEncoded,
    /// JSON 请求体语义：禁止误将 `+`/`%` 按表单 URL 编码解码，仅当单遍扫到 `\` 时解码检测 `\u00XX` 等逃逸绕过。
    JsonEscaped,
}

/// 返回对应规则的门控掩码位。
const fn rule_gate_bit(rule: WafRule) -> u8 {
    match rule {
        WafRule::SqlInjection => GATE_SQLI,
        WafRule::Xss => GATE_XSS,
        WafRule::PathTraversal => GATE_PATH,
        WafRule::CommandInjection => GATE_CMD,
        WafRule::ProtocolViolation => GATE_PROTO,
    }
}

struct CompiledRuleEntry {
    rule: WafRule,
    gate_bit: u8,
    regex: Regex,
}

/// 单遍快速门控扫描摘要：在同一个 16 字节块循环内同时采集 5 类 WAF 门控标记、局部起点以及
/// JSON 转义 / URL 编码触发位置，彻底消灭后续二次遍历扫描（如重复 `position('\\')`）。
#[derive(Default)]
struct ScanSummary {
    gates: u8,
    first_path_pos: Option<usize>,
    first_cmd_pos: Option<usize>,
    first_proto_pos: Option<usize>,
    first_backslash: Option<usize>,
    has_url_decode_hint: bool,
    last_eq_pos: Option<usize>,
}

/// 预编译 WAF 纯字节自动机集合。
///
/// # 设计原理（Why）
/// 1. 全部规则使用 `regex::bytes::Regex` 并关闭 Unicode，彻底省去每请求 `from_utf8_lossy`；
/// 2. 16 字节块级无分支快筛在一遍扫描内同步定位 WAF 触发锚点与解码逃逸字符（`\` / `%` / `+`），
///    合法负载免进正则表达式与 Aho-Corasick 自动机，同时无需对同一 24KB 数据做第二遍扫荡；
/// 3. 对锚点前缀固定的规则（PathTraversal / CommandInjection / ProtocolViolation）从首个触发位置切片校验。
pub(super) struct CompiledWafRules {
    entries: Vec<CompiledRuleEntry>,
    enabled_gates: u8,
}

impl CompiledWafRules {
    /// 编译一组规则的纯字节正则自动机。
    pub(super) fn compile(rules: &[WafRule]) -> anyhow::Result<Self> {
        let mut entries = Vec::with_capacity(rules.len());
        let mut enabled_gates = 0u8;
        for &rule in rules {
            let regex = RegexBuilder::new(rule.pattern())
                .unicode(false)
                .build()
                .map_err(|e| anyhow::anyhow!("编译 WAF 字节正则 [{:?}] 失败: {:?}", rule, e))?;
            let gate_bit = rule_gate_bit(rule);
            enabled_gates |= gate_bit;
            entries.push(CompiledRuleEntry {
                rule,
                gate_bit,
                regex,
            });
        }
        Ok(Self {
            entries,
            enabled_gates,
        })
    }

    /// 扫描单块原始字节切片（独立调用或单测复用）。
    pub(super) fn inspect_bytes(&self, bytes: &[u8]) -> Option<WafRule> {
        if bytes.is_empty() || self.entries.is_empty() {
            return None;
        }
        let summary = scan_fast::<false>(bytes);
        self.verify_with_summary(bytes, &summary)
    }

    /// 依据单遍扫描摘要验证命中的具体规则，对固定起始字符规则从首个命中点切片缩短正则跨度。
    fn verify_with_summary(&self, bytes: &[u8], summary: &ScanSummary) -> Option<WafRule> {
        let gates = summary.gates & self.enabled_gates;
        if gates == 0 {
            return None;
        }
        for entry in &self.entries {
            if (gates & entry.gate_bit) == 0 {
                continue;
            }
            let slice = match entry.rule {
                WafRule::PathTraversal => summary.first_path_pos.map_or(bytes, |pos| &bytes[pos..]),
                WafRule::CommandInjection => {
                    summary.first_cmd_pos.map_or(bytes, |pos| &bytes[pos..])
                }
                WafRule::ProtocolViolation => {
                    summary.first_proto_pos.map_or(bytes, |pos| &bytes[pos..])
                }
                WafRule::SqlInjection | WafRule::Xss => bytes,
            };
            if entry.regex.is_match(slice) {
                return Some(entry.rule);
            }
        }
        None
    }

    /// 依据协议语义执行原始检查及按需解码规范化扫描（单遍采集所有提示，合法场景零二次扫描）。
    pub(super) fn inspect_normalized_bytes(
        &self,
        bytes: &[u8],
        mode: DecodeMode,
    ) -> Option<WafRule> {
        if bytes.is_empty() || self.entries.is_empty() {
            return None;
        }

        match mode {
            DecodeMode::JsonEscaped => {
                let summary = scan_fast::<false>(bytes);
                if let Some(rule) = self.verify_with_summary(bytes, &summary) {
                    return Some(rule);
                }
                let first_bs = summary.first_backslash?;
                // 先无分配扫描确认存在可解码转义并计算精确输出长度，避免仅含非法反斜杠时
                // 分配整包缓冲或二次扫描；存在可解码转义时按精确容量一次性构造。
                let (first_decodable, decoded_len) = scan_json_escapes(bytes, first_bs)?;
                let mut buf = Vec::with_capacity(decoded_len);
                if decode_json_escapes_from(bytes, first_decodable, &mut buf) {
                    return self.inspect_bytes(&buf);
                }
                None
            }
            DecodeMode::PercentOnly | DecodeMode::FormEncoded => {
                let decode_plus = mode == DecodeMode::FormEncoded;
                let summary = scan_fast::<true>(bytes);
                if let Some(rule) = self.verify_with_summary(bytes, &summary) {
                    return Some(rule);
                }
                if !summary.has_url_decode_hint {
                    return None;
                }

                let mut buf_a = Vec::new();
                if !percent_decode_bytes_into(bytes, decode_plus, &mut buf_a) {
                    return None;
                }
                if let Some(rule) = self.inspect_bytes(&buf_a) {
                    return Some(rule);
                }

                // 多轮解码复用两块缓冲，避免每轮新建 Vec 分配。
                let mut buf_b = Vec::new();
                for _ in 1..MAX_DECODE_ROUNDS {
                    if !percent_decode_bytes_into(&buf_a, decode_plus, &mut buf_b) {
                        break;
                    }
                    if let Some(rule) = self.inspect_bytes(&buf_b) {
                        return Some(rule);
                    }
                    std::mem::swap(&mut buf_a, &mut buf_b);
                }
                None
            }
        }
    }
}

#[inline(always)]
fn is_protocol_head_byte(b: Option<&u8>) -> bool {
    matches!(b, Some(b'G' | b'P' | b'D' | b'H'))
}

/// 16 字节并行友好的纯位运算块判定：无查表指针依赖、无局部分支，编译期展开成紧凑 SIMD 比较链。
///
/// 对正常 JSON 文本常见的单独 `:`、`-`、`u`、`x` 通过相邻字节 (`b1`) 零误报过滤：
/// 仅在真实触发危险双字节组合（`--`, `..`, `.%`, `%2`, `$(`, `t:`, `a:`, `un`, `ex`）
/// 或单字节危险符号时返回 `true`。
#[inline(always)]
fn chunk16_has_trigger<const TRACK_URL: bool>(w: &[u8; 17]) -> bool {
    let mut hit = false;
    let mut j = 0;
    while j < 16 {
        let b0 = w[j];
        let b1 = w[j + 1];
        let b0_lc = b0 | 0x20;
        let b1_lc = b1 | 0x20;

        let single = matches!(
            b0,
            b'=' | b';' | b'\'' | b'<' | b'|' | b'&' | b'`' | b'\r' | b'\n' | b'\\'
        ) || (TRACK_URL && matches!(b0, b'%' | b'+'));

        let pair = (b0 == b'-' && b1 == b'-')
            || (b0 == b'.' && (b1 == b'.' || b1 == b'%'))
            || (b0 == b'%' && b1 == b'2')
            || (b0 == b'$' && b1 == b'(')
            || ((b0_lc == b't' || b0_lc == b'a') && b1 == b':')
            || (b0_lc == b'u' && b1_lc == b'n')
            || (b0_lc == b'e' && b1_lc == b'x');

        hit |= single | pair;
        j += 1;
    }
    hit
}

/// 仅对命中块的 `[start..end)` 区间精确记录 WAF 门控标记与转义偏移。
#[inline(never)]
fn record_chunk_details<const TRACK_URL: bool>(
    bytes: &[u8],
    start: usize,
    end: usize,
    summary: &mut ScanSummary,
) {
    let len = bytes.len();
    for i in start..end {
        let b0 = bytes[i];
        match b0 {
            b'=' => {
                summary.gates |= GATE_SQLI;
                summary.last_eq_pos = Some(i);
            }
            b';' => {
                summary.gates |= GATE_SQLI | GATE_CMD;
                summary.first_cmd_pos.get_or_insert(i);
            }
            b'\'' => summary.gates |= GATE_SQLI,
            b'<' => summary.gates |= GATE_XSS,
            b'|' | b'&' | b'`' => {
                summary.gates |= GATE_CMD;
                summary.first_cmd_pos.get_or_insert(i);
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                summary.gates |= GATE_CMD;
                summary.first_cmd_pos.get_or_insert(i);
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => summary.gates |= GATE_SQLI,
            b'.' if matches!(bytes.get(i + 1), Some(b'.' | b'%')) => {
                summary.gates |= GATE_PATH;
                summary.first_path_pos.get_or_insert(i);
            }
            b'%' => {
                if i + 2 < len && bytes[i + 1] == b'2' && bytes[i + 2].eq_ignore_ascii_case(&b'e') {
                    summary.gates |= GATE_PATH;
                    summary.first_path_pos.get_or_insert(i);
                }
                if TRACK_URL
                    && i + 2 < len
                    && hex_val(bytes[i + 1]).is_some()
                    && hex_val(bytes[i + 2]).is_some()
                {
                    summary.has_url_decode_hint = true;
                }
            }
            b'+' if TRACK_URL => summary.has_url_decode_hint = true,
            b'\\' => {
                summary.first_backslash.get_or_insert(i);
            }
            b't' | b'T' if i >= 9 && bytes.get(i + 1) == Some(&b':') => {
                if bytes[i - 9..=i + 1].eq_ignore_ascii_case(b"javascript:") {
                    summary.gates |= GATE_XSS;
                }
            }
            b'a' | b'A' if i >= 3 && bytes.get(i + 1) == Some(&b':') => {
                if bytes[i - 3..=i + 1].eq_ignore_ascii_case(b"data:") {
                    summary.gates |= GATE_XSS;
                }
            }
            b'\r' => {
                let next_after_cr = if bytes.get(i + 1) == Some(&b'\n') {
                    bytes.get(i + 2)
                } else {
                    bytes.get(i + 1)
                };
                if is_protocol_head_byte(next_after_cr) {
                    summary.gates |= GATE_PROTO;
                    summary.first_proto_pos.get_or_insert(i);
                }
            }
            b'\n' if is_protocol_head_byte(bytes.get(i + 1)) => {
                summary.gates |= GATE_PROTO;
                summary.first_proto_pos.get_or_insert(i);
            }
            b'u' | b'U' if i + 5 <= len && bytes[i + 1..i + 5].eq_ignore_ascii_case(b"nion") => {
                summary.gates |= GATE_SQLI;
            }
            b'e' | b'E' if i + 4 <= len && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"xec") => {
                summary.gates |= GATE_SQLI;
            }
            _ => {}
        }
    }
}

/// 单遍块级快速门控扫描。
fn scan_fast<const TRACK_URL: bool>(bytes: &[u8]) -> ScanSummary {
    let mut summary = ScanSummary::default();
    let len = bytes.len();
    let mut i = 0;

    while i + 17 <= len {
        let Ok(win): Result<&[u8; 17], _> = bytes[i..i + 17].try_into() else {
            break;
        };
        if chunk16_has_trigger::<TRACK_URL>(win) {
            record_chunk_details::<TRACK_URL>(bytes, i, i + 16, &mut summary);
        }
        i += 16;
    }

    if i < len {
        record_chunk_details::<TRACK_URL>(bytes, i, len, &mut summary);
    }

    if let Some(eq_pos) = summary.last_eq_pos
        && (summary.gates & GATE_XSS) == 0
        && bytes[..eq_pos]
            .windows(2)
            .any(|w| w.eq_ignore_ascii_case(b"on"))
    {
        summary.gates |= GATE_XSS;
    }

    summary
}

/// 无分配预扫描 JSON 转义：返回首个可解码转义偏移与解码后的精确字节长度。
///
/// 仅当存在可实际缩减长度或改变内容的合法转义（`/` `"` `\` `n` `r` `t` `\u00XX`）
/// 时才返回 `Some`，从而避免对普通非法反斜杠分配整包缓冲。
fn scan_json_escapes(bytes: &[u8], first_bs: usize) -> Option<(usize, usize)> {
    let mut i = first_bs;
    let mut savings = 0usize;
    let mut first_decodable = None;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let advance: Option<usize> = match bytes[i + 1] {
                b'/' | b'"' | b'\\' | b'n' | b'r' | b't' => Some(2),
                b'u' if i + 5 < bytes.len() && bytes[i + 2] == b'0' && bytes[i + 3] == b'0' => {
                    match (hex_val(bytes[i + 4]), hex_val(bytes[i + 5])) {
                        (Some(_), Some(_)) => Some(6),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(advance) = advance {
                first_decodable.get_or_insert(i);
                savings = savings.saturating_add(advance.saturating_sub(1));
                i += advance;
                continue;
            }
        }
        i += 1;
    }
    first_decodable.map(|first| (first, bytes.len().saturating_sub(savings)))
}

/// 从单遍扫描已知的首个 `\` 偏移 `first_bs` 起解码 JSON 转义逃逸，消除重复的 `position('\\')` 扫描。
fn decode_json_escapes_from(bytes: &[u8], first_bs: usize, out: &mut Vec<u8>) -> bool {
    out.clear();
    out.reserve(bytes.len().saturating_sub(first_bs));
    out.extend_from_slice(&bytes[..first_bs]);

    let mut changed = false;
    let mut i = first_bs;
    let mut plain_start = first_bs;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let decoded_byte = match bytes[i + 1] {
                b'/' => Some((b'/', 2)),
                b'"' => Some((b'"', 2)),
                b'\\' => Some((b'\\', 2)),
                b'n' => Some((b'\n', 2)),
                b'r' => Some((b'\r', 2)),
                b't' => Some((b'\t', 2)),
                b'u' if i + 5 < bytes.len() && bytes[i + 2] == b'0' && bytes[i + 3] == b'0' => {
                    match (hex_val(bytes[i + 4]), hex_val(bytes[i + 5])) {
                        (Some(h), Some(l)) => Some(((h << 4) | l, 6)),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some((b, advance)) = decoded_byte {
                if plain_start < i {
                    out.extend_from_slice(&bytes[plain_start..i]);
                }
                out.push(b);
                i += advance;
                plain_start = i;
                changed = true;
                continue;
            }
        }
        i += 1;
    }

    if !changed {
        out.clear();
        return false;
    }
    if plain_start < bytes.len() {
        out.extend_from_slice(&bytes[plain_start..]);
    }
    true
}
