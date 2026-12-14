use galax_model::url_util::percent_decode_bytes_into;
use regex::bytes::{Regex, RegexBuilder};

use super::WafRule;

/// 多轮 URL 解码检测最大轮数：覆盖常见双重/三重编码绕过，同时防止大请求体陷入 CPU 放大。
const MAX_DECODE_ROUNDS: usize = 3;

const GATE_SQLI: u8 = 1 << 0;
const GATE_XSS: u8 = 1 << 1;
const GATE_PATH: u8 = 1 << 2;
const GATE_CMD: u8 = 1 << 3;
const GATE_PROTO: u8 = 1 << 4;

/// 字节快速门控分类表：仅标记 5 类 WAF 规则在字节流中必定触发的稀少起始/锚点字节，
/// 其余 ~92% 常用字符映射到 0，使合法负载单遍循环无需进入分支判定。
const fn build_fast_gate_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    lut[b'=' as usize] = 1;
    lut[b';' as usize] = 2;
    lut[b'\'' as usize] = 3;
    lut[b'<' as usize] = 4;
    lut[b'|' as usize] = 5;
    lut[b'&' as usize] = 5;
    lut[b'`' as usize] = 5;
    lut[b'$' as usize] = 6;
    lut[b'-' as usize] = 7;
    lut[b'.' as usize] = 8;
    lut[b'%' as usize] = 9;
    lut[b':' as usize] = 10;
    lut[b'\r' as usize] = 11;
    lut[b'\n' as usize] = 12;
    lut[b'u' as usize] = 13;
    lut[b'U' as usize] = 13;
    lut[b'x' as usize] = 14;
    lut[b'X' as usize] = 14;
    lut
}

static FAST_GATE_LUT: [u8; 256] = build_fast_gate_lut();

/// 请求输入解码与规范化策略，按协议字段与 `Content-Type` 精确区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecodeMode {
    /// 仅解码合法 `%XX`，保留 `+`（URI 路径、请求头）。
    PercentOnly,
    /// 解码 `%XX` 与 `+`（Query 参数、`application/x-www-form-urlencoded` 或未标注类型的兼容正文）。
    FormEncoded,
    /// JSON 请求体语义：禁止误将 `+`/`%` 按表单 URL 编码解码，仅当出现 JSON 反斜杠转义时解码检测绕过。
    JsonEscaped,
}

impl WafRule {
    /// 返回对应规则的门控掩码位。
    const fn gate_bit(self) -> u8 {
        match self {
            WafRule::SqlInjection => GATE_SQLI,
            WafRule::Xss => GATE_XSS,
            WafRule::PathTraversal => GATE_PATH,
            WafRule::CommandInjection => GATE_CMD,
            WafRule::ProtocolViolation => GATE_PROTO,
        }
    }
}

struct CompiledRuleEntry {
    rule: WafRule,
    gate_bit: u8,
    regex: Regex,
}

/// 预编译 WAF 纯字节自动机集合：
/// 1. 使用 `regex::bytes::Regex` 并强制 `unicode(false)`，避免每请求先执行全量 `from_utf8_lossy`；
/// 2. 与单遍字节指纹门控器联动，合法流量在几十纳秒内直接放行，免于驱动全包 Aho-Corasick DFA。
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
            let gate_bit = rule.gate_bit();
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

    /// 扫描单块原始字节切片：先经单遍必要字节指纹门控快筛，仅当命中对应规则门控位时
    /// 才唤醒该条轻量化字节正则执行精确校验。
    pub(super) fn inspect_bytes(&self, bytes: &[u8]) -> Option<WafRule> {
        if bytes.is_empty() || self.entries.is_empty() {
            return None;
        }
        let gates = scan_byte_gates(bytes) & self.enabled_gates;
        if gates == 0 {
            return None;
        }
        for entry in &self.entries {
            if (gates & entry.gate_bit) != 0 && entry.regex.is_match(bytes) {
                return Some(entry.rule);
            }
        }
        None
    }

    /// 依据协议语义执行原始检查及按需多轮解码规范化扫描。
    pub(super) fn inspect_normalized_bytes(
        &self,
        bytes: &[u8],
        mode: DecodeMode,
    ) -> Option<WafRule> {
        if let Some(rule) = self.inspect_bytes(bytes) {
            return Some(rule);
        }
        if bytes.is_empty() || self.entries.is_empty() {
            return None;
        }

        let mut buf_a = Vec::new();
        let mut buf_b = Vec::new();

        match mode {
            DecodeMode::JsonEscaped => {
                if decode_json_escapes_into(bytes, &mut buf_a)
                    && let Some(rule) = self.inspect_bytes(&buf_a)
                {
                    return Some(rule);
                }
                None
            }
            DecodeMode::PercentOnly | DecodeMode::FormEncoded => {
                let decode_plus = mode == DecodeMode::FormEncoded;
                if !percent_decode_bytes_into(bytes, decode_plus, &mut buf_a) {
                    return None;
                }
                if let Some(rule) = self.inspect_bytes(&buf_a) {
                    return Some(rule);
                }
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

/// 判断字节是否在指定长度后紧接目标 HTTP 方法/版本前缀（用于换行协议走私门控）。
#[inline]
fn is_protocol_head_byte(b: Option<&u8>) -> bool {
    matches!(b, Some(b'G' | b'P' | b'D' | b'H'))
}

/// 单遍线性字节指纹门控器（严格充要超集：任何能被对应 `WafRule` 匹配上的字节序列
/// 均必然触发相应门控位）。
///
/// # 设计原理（Why）
/// 此前 `RegexSet` 将 5 条正则含大小写与短分支特征全部编译入全局 Aho-Corasick DFA，
/// 导致合法 24KB JSON 也需逐字节查表消耗 ~8.2% CPU。本函数通过静态 256 字节 LUT 跳过
/// 所有普通字符，仅对稀少触发字节执行 O(1) 上下文确认；99%+ 合法负载一次扫完即零正则返回。
fn scan_byte_gates(bytes: &[u8]) -> u8 {
    let len = bytes.len();
    let mut mask = 0u8;
    let mut last_eq = None;

    for (i, &b) in bytes.iter().enumerate() {
        let tag = FAST_GATE_LUT[b as usize];
        if tag == 0 {
            continue;
        }
        match tag {
            1 => {
                mask |= GATE_SQLI;
                last_eq = Some(i);
            }
            2 => mask |= GATE_SQLI | GATE_CMD,
            3 => mask |= GATE_SQLI,
            4 => mask |= GATE_XSS,
            5 => mask |= GATE_CMD,
            6 => {
                if bytes.get(i + 1) == Some(&b'(') {
                    mask |= GATE_CMD;
                }
            }
            7 => {
                if bytes.get(i + 1) == Some(&b'-') {
                    mask |= GATE_SQLI;
                }
            }
            8 => {
                if matches!(bytes.get(i + 1), Some(b'.' | b'%')) {
                    mask |= GATE_PATH;
                }
            }
            9 => {
                if i + 2 < len && bytes[i + 1] == b'2' && bytes[i + 2].eq_ignore_ascii_case(&b'e') {
                    mask |= GATE_PATH;
                }
            }
            10 => {
                let is_js = i >= 10 && bytes[i - 10..=i].eq_ignore_ascii_case(b"javascript:");
                let is_data = i >= 4 && bytes[i - 4..=i].eq_ignore_ascii_case(b"data:");
                if is_js || is_data {
                    mask |= GATE_XSS;
                }
            }
            11 => {
                let next_after_cr = if bytes.get(i + 1) == Some(&b'\n') {
                    bytes.get(i + 2)
                } else {
                    bytes.get(i + 1)
                };
                if is_protocol_head_byte(next_after_cr) {
                    mask |= GATE_PROTO;
                }
            }
            12 => {
                if is_protocol_head_byte(bytes.get(i + 1)) {
                    mask |= GATE_PROTO;
                }
            }
            13 => {
                if i + 5 <= len && bytes[i + 1..i + 5].eq_ignore_ascii_case(b"nion") {
                    mask |= GATE_SQLI;
                }
            }
            14 if i >= 1 && i + 2 < len && bytes[i - 1..i + 3].eq_ignore_ascii_case(b"exec") => {
                mask |= GATE_SQLI;
            }
            _ => {}
        }
    }

    if let Some(eq_pos) = last_eq
        && (mask & GATE_XSS) == 0
        && bytes[..eq_pos]
            .windows(2)
            .any(|w| w.eq_ignore_ascii_case(b"on"))
    {
        mask |= GATE_XSS;
    }

    mask
}

/// 轻量化 JSON 文本转义解码器：仅当输入包含 `\` 时解析 ASCII 范围的 `\u00XX` 与 `\/` / `\n` / `\r`
/// 逃逸绕过（如 `\u003cscript\u003e`），无 `\` 则零分配直接返回 `false`。
fn decode_json_escapes_into(bytes: &[u8], out: &mut Vec<u8>) -> bool {
    let Some(first_bs) = bytes.iter().position(|&b| b == b'\\') else {
        return false;
    };

    out.clear();
    out.reserve(bytes.len());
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
                    match (
                        galax_model::url_util::hex_val(bytes[i + 4]),
                        galax_model::url_util::hex_val(bytes[i + 5]),
                    ) {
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
