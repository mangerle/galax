//! WAF 检测前变换管线（仅用于检测归约，绝不修改转发给上游的原始请求）。
//!
//! # 设计原理（Why）
//! - 攻击者常用多层 Percent-Encoding、HTML 实体、JSON 转义、Unicode 兼容字符与 SQL 注释绕过
//!   固定特征匹配；管线对每个输入按协议语义生成有限数量的派生视图，原始视图始终保留；
//! - 净化与解码均设置最大轮数与输出规模上限，避免编码膨胀或无限归一化造成 CPU 放大；
//! - SQL 注释剥离与空白压缩只生成独立检测视图，不篡改原始请求字节，防止上游收到语义被改写的载荷。

use std::borrow::Cow;

use galax_model::url_util::{hex_val, percent_decode_bytes_into};
use unicode_normalization::UnicodeNormalization;

/// 变换管线最大迭代轮数，覆盖常见二重/三重编码绕过并限制 CPU 开销。
pub(crate) const MAX_TRANSFORM_ROUNDS: usize = 3;
/// 派生视图最大数量，防止极端编码输入构造过多中间缓冲。
const MAX_DERIVED_VIEWS: usize = 5;

/// 输入解码模式，按协议字段与请求体语义选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeMode {
    /// 仅解码合法 `%XX`，保留 `+`（URI 路径、请求头、Cookie 与显式非表单正文）。
    PercentOnly,
    /// 解码 `%XX` 与 `+`（Query 参数、表单正文与未标注类型的兼容正文）。
    FormEncoded,
    /// JSON 语义：先解码 `\uXXXX` 等转义，再按需做多轮 Percent/HTML/Unicode 归约。
    JsonEscaped,
}

/// 单个输入的原始视图与派生视图集合。
pub(crate) struct TransformViews<'a> {
    raw: &'a [u8],
    derived: Vec<Vec<u8>>,
}

impl<'a> TransformViews<'a> {
    /// 为输入构建原始视图及按需生成的解码归约视图。
    pub(crate) fn build(bytes: &'a [u8], mode: DecodeMode, include_sql_norm: bool) -> Self {
        let mut derived = Vec::new();
        if bytes.is_empty() || !needs_any_transform(bytes, mode, include_sql_norm) {
            return Self {
                raw: bytes,
                derived,
            };
        }

        let mut current: Cow<'a, [u8]> = Cow::Borrowed(bytes);
        for round in 0..MAX_TRANSFORM_ROUNDS {
            let mut changed = false;
            if mode == DecodeMode::JsonEscaped
                && round == 0
                && let Some(decoded) = decode_json_escapes(current.as_ref())
            {
                current = Cow::Owned(decoded);
                changed = true;
            }
            if let Some(decoded) =
                decode_percent_if_hint(current.as_ref(), mode == DecodeMode::FormEncoded)
            {
                current = Cow::Owned(decoded);
                changed = true;
            }
            if let Some(decoded) = decode_html_if_hint(current.as_ref()) {
                current = Cow::Owned(decoded);
                changed = true;
            }
            if let Some(folded) = fold_nfkc_if_needed(current.as_ref()) {
                current = Cow::Owned(folded);
                changed = true;
            }
            if !changed {
                break;
            }
            if current.as_ref() == bytes
                || derived
                    .last()
                    .is_some_and(|last| last.as_slice() == current.as_ref())
            {
                break;
            }
            derived.push(current.as_ref().to_vec());
            if derived.len() >= MAX_DERIVED_VIEWS {
                break;
            }
        }

        if include_sql_norm
            && let Some(normalized) = normalize_sql_view(current.as_ref())
            && normalized.as_slice() != bytes
            && !derived
                .iter()
                .any(|view| view.as_slice() == normalized.as_slice())
            && derived.len() < MAX_DERIVED_VIEWS
        {
            derived.push(normalized);
        }

        Self {
            raw: bytes,
            derived,
        }
    }

    /// 按“原始视图优先、派生视图随后”的顺序迭代全部检测视图。
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u8]> {
        std::iter::once(self.raw).chain(self.derived.iter().map(Vec::as_slice))
    }
}

/// 快速判断输入是否可能触发任一变换，避免正常请求无谓分配。
fn needs_any_transform(bytes: &[u8], mode: DecodeMode, include_sql_norm: bool) -> bool {
    let primary = match mode {
        DecodeMode::JsonEscaped => bytes.contains(&b'\\') || bytes.contains(&b'%'),
        DecodeMode::FormEncoded => bytes.contains(&b'%') || bytes.contains(&b'+'),
        DecodeMode::PercentOnly => bytes.contains(&b'%'),
    };
    if primary || bytes.contains(&b'&') || bytes.iter().any(|b| !b.is_ascii()) {
        return true;
    }
    include_sql_norm && needs_sql_normalize_hint(bytes)
}

fn needs_sql_normalize_hint(bytes: &[u8]) -> bool {
    if bytes.windows(2).any(|pair| pair == b"/*" || pair == b"--") || bytes.contains(&b'#') {
        return true;
    }
    bytes
        .iter()
        .any(|b| matches!(b, b'\t' | b'\r' | b'\n' | 0x0b | 0x0c))
        || bytes
            .windows(2)
            .any(|pair| pair[0] == b' ' && pair[1] == b' ')
}

fn decode_percent_if_hint(input: &[u8], decode_plus: bool) -> Option<Vec<u8>> {
    if !input.contains(&b'%') && !(decode_plus && input.contains(&b'+')) {
        return None;
    }
    let mut out = Vec::with_capacity(input.len());
    percent_decode_bytes_into(input, decode_plus, &mut out).then_some(out)
}

fn decode_html_if_hint(input: &[u8]) -> Option<Vec<u8>> {
    if !input.contains(&b'&') {
        return None;
    }
    decode_html_entities(input)
}

fn fold_nfkc_if_needed(input: &[u8]) -> Option<Vec<u8>> {
    if input.iter().all(u8::is_ascii) {
        return None;
    }
    let text = std::str::from_utf8(input).ok()?;
    let mut orig = text.chars();
    let mut folded = text.nfkc();
    loop {
        match (orig.next(), folded.next()) {
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return None,
            _ => break,
        }
    }
    let normalized: String = text.nfkc().collect();
    let bytes = normalized.into_bytes();
    (bytes.as_slice() != input).then_some(bytes)
}

/// 解码 JSON 字符串转义（含 `\uXXXX` 与代理对），非法转义按字面保留。
fn decode_json_escapes(input: &[u8]) -> Option<Vec<u8>> {
    if !input.contains(&b'\\') {
        return None;
    }
    let mut out = Vec::with_capacity(input.len());
    let mut changed = false;
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'\\' || i + 1 >= input.len() {
            out.push(input[i]);
            i += 1;
            continue;
        }
        match input[i + 1] {
            b'/' => {
                out.push(b'/');
                i += 2;
                changed = true;
            }
            b'"' => {
                out.push(b'"');
                i += 2;
                changed = true;
            }
            b'\\' => {
                out.push(b'\\');
                i += 2;
                changed = true;
            }
            b'n' => {
                out.push(b'\n');
                i += 2;
                changed = true;
            }
            b'r' => {
                out.push(b'\r');
                i += 2;
                changed = true;
            }
            b't' => {
                out.push(b'\t');
                i += 2;
                changed = true;
            }
            b'b' => {
                out.push(0x08);
                i += 2;
                changed = true;
            }
            b'f' => {
                out.push(0x0c);
                i += 2;
                changed = true;
            }
            b'u' => {
                if let Some((ch, consumed)) = decode_json_unicode(input, i) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    i += consumed;
                    changed = true;
                } else {
                    out.push(b'\\');
                    i += 1;
                }
            }
            _ => {
                out.push(b'\\');
                i += 1;
            }
        }
    }
    changed.then_some(out)
}

/// 解析 `\uXXXX`（含高位代理后接低位代理），返回字符与消耗字节数。
fn decode_json_unicode(input: &[u8], start: usize) -> Option<(char, usize)> {
    let first = parse_hex4(input, start + 2)?;
    if (0xD800..=0xDBFF).contains(&first) {
        let next = start + 6;
        if next + 6 <= input.len()
            && input[next] == b'\\'
            && input[next + 1] == b'u'
            && let Some(second) = parse_hex4(input, next + 2)
            && (0xDC00..=0xDFFF).contains(&second)
        {
            let combined = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
            let ch = char::from_u32(combined)?;
            return Some((ch, 12));
        }
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&first) {
        return None;
    }
    let ch = char::from_u32(first)?;
    Some((ch, 6))
}

fn parse_hex4(input: &[u8], start: usize) -> Option<u32> {
    let end = start.checked_add(4)?;
    let slice = input.get(start..end)?;
    let mut value = 0u32;
    for &byte in slice {
        value = (value << 4) | u32::from(hex_val(byte)?);
    }
    Some(value)
}

/// 解码常见 HTML 命名实体与十进制/十六进制数字实体。
fn decode_html_entities(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut changed = false;
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'&'
            && let Some((ch, next)) = decode_entity_at(input, i)
        {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            i = next;
            changed = true;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    changed.then_some(out)
}

fn decode_entity_at(input: &[u8], start: usize) -> Option<(char, usize)> {
    let mut i = start + 1;
    if i >= input.len() {
        return None;
    }
    if input[i] == b'#' {
        i += 1;
        let hex = i < input.len() && matches!(input[i], b'x' | b'X');
        if hex {
            i += 1;
        }
        let max_digits = if hex { 6 } else { 7 };
        let digits_start = i;
        let mut value = 0u32;
        while i < input.len() && i - digits_start < max_digits {
            let digit = if hex {
                hex_val(input[i]).map(u32::from)
            } else if input[i].is_ascii_digit() {
                Some(u32::from(input[i] - b'0'))
            } else {
                None
            };
            let Some(digit) = digit else { break };
            value = value
                .saturating_mul(if hex { 16 } else { 10 })
                .saturating_add(digit);
            i += 1;
        }
        if i == digits_start {
            return None;
        }
        if i < input.len() && input[i] == b';' {
            i += 1;
        }
        return char::from_u32(value).map(|ch| (ch, i));
    }
    let name_start = i;
    while i < input.len() && input[i].is_ascii_alphanumeric() && i - name_start < 12 {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let ch = named_entity(&input[name_start..i])?;
    if i < input.len() && input[i] == b';' {
        i += 1;
    }
    Some((ch, i))
}

fn named_entity(name: &[u8]) -> Option<char> {
    let mappings: &[(&[u8], char)] = &[
        (b"amp", '&'),
        (b"lt", '<'),
        (b"gt", '>'),
        (b"quot", '"'),
        (b"apos", '\''),
        (b"sol", '/'),
        (b"bsol", '\\'),
        (b"lpar", '('),
        (b"rpar", ')'),
        (b"colon", ':'),
        (b"semi", ';'),
        (b"comma", ','),
        (b"period", '.'),
        (b"excl", '!'),
        (b"num", '#'),
        (b"dollar", '$'),
        (b"percnt", '%'),
        (b"plus", '+'),
        (b"equals", '='),
        (b"quest", '?'),
        (b"commat", '@'),
        (b"lsqb", '['),
        (b"rsqb", ']'),
        (b"lcub", '{'),
        (b"rcub", '}'),
        (b"verbar", '|'),
        (b"lowbar", '_'),
        (b"grave", '`'),
        (b"hat", '^'),
        (b"ast", '*'),
        (b"tab", '\t'),
        (b"newline", '\n'),
    ];
    mappings
        .iter()
        .find(|(entity, _)| name.eq_ignore_ascii_case(entity))
        .map(|(_, ch)| *ch)
}

/// 生成 SQL 注释剥离/版本注释展开/空白压缩检测视图。
pub(crate) fn normalize_sql_view(input: &[u8]) -> Option<Vec<u8>> {
    if !needs_sql_normalize_hint(input) {
        return None;
    }
    let mut out = Vec::with_capacity(input.len());
    write_sql_normalized(input, &mut out, 0);
    (out.as_slice() != input).then_some(out)
}

fn write_sql_normalized(input: &[u8], out: &mut Vec<u8>, depth: u8) {
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'/' && input.get(i + 1) == Some(&b'*') {
            if input.get(i + 2) == Some(&b'!')
                && let Some(rel_end) = find_subslice(&input[i + 3..], b"*/")
            {
                let end = i + 3 + rel_end;
                let mut inner_start = i + 3;
                while inner_start < end && input[inner_start].is_ascii_digit() {
                    inner_start += 1;
                }
                if depth < 2 {
                    push_single_space(out);
                    write_sql_normalized(&input[inner_start..end], out, depth + 1);
                    push_single_space(out);
                }
                i = end + 2;
                continue;
            }
            if let Some(rel_end) = find_subslice(&input[i + 2..], b"*/") {
                push_single_space(out);
                i = i + 2 + rel_end + 2;
                continue;
            }
            push_single_space(out);
            break;
        }
        if input[i] == b'-'
            && input.get(i + 1) == Some(&b'-')
            && input.get(i + 2).is_none_or(u8::is_ascii_whitespace)
        {
            push_single_space(out);
            i += 2;
            while i < input.len() && !matches!(input[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if input[i] == b'#' {
            push_single_space(out);
            i += 1;
            while i < input.len() && !matches!(input[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if input[i].is_ascii_whitespace() {
            push_single_space(out);
            i += 1;
            while i < input.len() && input[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
}

fn push_single_space(out: &mut Vec<u8>) {
    if !out.is_empty() && out.last() != Some(&b' ') {
        out.push(b' ');
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flattened(views: &TransformViews<'_>) -> Vec<Vec<u8>> {
        views.iter().map(<[u8]>::to_vec).collect()
    }

    #[test]
    fn transforms_nested_url_and_html_entities() {
        let views = TransformViews::build(b"%253Cscript%253E", DecodeMode::FormEncoded, true);
        assert!(
            views.iter().any(|view| view == b"<script>"),
            "多重 URL 编码应归约出明文脚本标签: {:?}",
            flattened(&views)
        );
        let views = TransformViews::build(b"&#x3c;script&#x3e;", DecodeMode::PercentOnly, true);
        assert!(views.iter().any(|view| view == b"<script>"));
        let views =
            TransformViews::build(b"&amp;#x3c;script&amp;#x3e;", DecodeMode::PercentOnly, true);
        assert!(
            views.iter().any(|view| view == b"<script>"),
            "HTML 实体二次编码应在多轮内归约: {:?}",
            flattened(&views)
        );
    }

    #[test]
    fn transforms_nfkc_fullwidth_and_json_escapes() {
        let fullwidth = "＜ｓｃｒｉｐｔ＞".as_bytes();
        let views = TransformViews::build(fullwidth, DecodeMode::PercentOnly, true);
        assert!(views.iter().any(|view| view == b"<script>"));

        let views = TransformViews::build(
            br#"{"html":"\u003cscript\u003e"}"#,
            DecodeMode::JsonEscaped,
            true,
        );
        assert!(
            views.iter().any(|view| {
                std::str::from_utf8(view).is_ok_and(|text| text.contains("<script>"))
            })
        );
    }

    #[test]
    fn sql_normalization_unwraps_version_comments_and_collapses_whitespace() {
        assert_eq!(
            normalize_sql_view(b"1 UNION/**/SELECT 1"),
            Some(b"1 UNION SELECT 1".to_vec())
        );
        assert_eq!(
            normalize_sql_view(b"/*!50000UNION*/ SELECT 1"),
            Some(b"UNION SELECT 1".to_vec())
        );
        assert_eq!(
            normalize_sql_view(b"1   UNION\tSELECT 1"),
            Some(b"1 UNION SELECT 1".to_vec())
        );
        assert_eq!(normalize_sql_view(b"hello world"), None);
    }

    #[test]
    fn form_plus_decoding_is_mode_specific() {
        let form = TransformViews::build(b"1+union+select+1", DecodeMode::FormEncoded, true);
        assert!(form.iter().any(|view| view == b"1 union select 1"));
        let raw = TransformViews::build(b"QUJDK2RlZg==", DecodeMode::PercentOnly, true);
        assert_eq!(raw.iter().count(), 1, "无编码提示时不应产生派生视图");
    }
}
