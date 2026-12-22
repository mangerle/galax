//! 纯 Rust XSS 词法检测引擎。
//!
//! # 设计原理（Why）
//! - 通过轻量 HTML 标签/属性词法解析识别 `<script`、事件处理器属性、`srcdoc` 等危险结构，
//!   避免正则 `on\w+=` 命中 `online=` 等普通文本造成误报；
//! - 独立识别 `javascript:`、`vbscript:`、`data:text/html` 等危险协议，并容忍协议字母间插入
//!   Tab/换行/控制字符的常见混淆；
//! - 对未包裹在标签内的事件处理器仅匹配已知事件名与属性边界，覆盖引号闭合突破场景。

const DANGEROUS_SCHEMES: &[&[u8]] = &[
    b"javascript:",
    b"vbscript:",
    b"data:text/html",
    b"data:image/svg+xml",
];

const KNOWN_EVENT_HANDLERS: &[&[u8]] = &[
    b"onabort",
    b"onblur",
    b"onchange",
    b"onclick",
    b"oncontextmenu",
    b"oncopy",
    b"oncut",
    b"ondblclick",
    b"ondrag",
    b"ondragend",
    b"ondragenter",
    b"ondragleave",
    b"ondragover",
    b"ondragstart",
    b"ondrop",
    b"onerror",
    b"onfocus",
    b"oninput",
    b"oninvalid",
    b"onkeydown",
    b"onkeypress",
    b"onkeyup",
    b"onload",
    b"onmousedown",
    b"onmouseenter",
    b"onmouseleave",
    b"onmousemove",
    b"onmouseout",
    b"onmouseover",
    b"onmouseup",
    b"onpaste",
    b"onpointerdown",
    b"onpointerover",
    b"onreset",
    b"onscroll",
    b"onsearch",
    b"onselect",
    b"onsubmit",
    b"ontoggle",
    b"onwheel",
    b"onanimationstart",
    b"onanimationend",
    b"onanimationiteration",
    b"ontransitionend",
    b"ontouchstart",
    b"onauxclick",
];

/// 检测输入视图是否包含 XSS 载荷结构。
pub(crate) fn detect_xss(input: &[u8]) -> bool {
    if input.is_empty() {
        return false;
    }
    contains_dangerous_scheme(input)
        || contains_html_tag_payload(input)
        || contains_dangling_event_handler(input)
}

fn contains_dangerous_scheme(input: &[u8]) -> bool {
    DANGEROUS_SCHEMES
        .iter()
        .any(|scheme| find_scheme_ignoring_controls(input, scheme))
}

fn find_scheme_ignoring_controls(input: &[u8], scheme: &[u8]) -> bool {
    let Some(&first) = scheme.first() else {
        return false;
    };
    for start in 0..input.len() {
        if input[start].eq_ignore_ascii_case(&first) && matches_scheme_at(input, start, scheme) {
            return true;
        }
    }
    false
}

fn matches_scheme_at(input: &[u8], start: usize, scheme: &[u8]) -> bool {
    let mut pos = start;
    for &wanted in scheme {
        while matches!(input.get(pos), Some(0 | b'\t' | b'\n' | b'\r')) {
            pos += 1;
        }
        match input.get(pos) {
            Some(byte) if byte.eq_ignore_ascii_case(&wanted) => pos += 1,
            _ => return false,
        }
    }
    true
}

fn contains_html_tag_payload(input: &[u8]) -> bool {
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'<' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if input.get(j) == Some(&b'/') {
            j += 1;
        }
        let name_start = j;
        while j < input.len()
            && (input[j].is_ascii_alphanumeric() || matches!(input[j], b'-' | b':' | b'_'))
        {
            j += 1;
        }
        let name = &input[name_start..j];
        if name.eq_ignore_ascii_case(b"script") {
            return true;
        }
        if !name.is_empty() && !matches!(name[0], b'!' | b'?') && parse_tag_attributes(input, j) {
            return true;
        }
        i = j.max(i + 1);
    }
    false
}

/// 解析标签属性；发现事件处理器赋值或 `srcdoc` 赋值即判定命中。
fn parse_tag_attributes(input: &[u8], mut i: usize) -> bool {
    while i < input.len() {
        while i < input.len() && (input[i].is_ascii_whitespace() || input[i] == b'/') {
            i += 1;
        }
        if i >= input.len() || input[i] == b'>' || input[i] == b'<' {
            return false;
        }
        let name_start = i;
        while i < input.len()
            && !matches!(
                input[i],
                b'=' | b'>' | b'/' | b'<' | b' ' | b'\t' | b'\r' | b'\n'
            )
        {
            i += 1;
        }
        let name = &input[name_start..i];
        if name.is_empty() {
            i += 1;
            continue;
        }
        while i < input.len() && input[i].is_ascii_whitespace() {
            i += 1;
        }
        if input.get(i) != Some(&b'=') {
            continue;
        }
        if is_event_handler_attr(name) || name.eq_ignore_ascii_case(b"srcdoc") {
            return true;
        }
        i += 1;
        while i < input.len() && input[i].is_ascii_whitespace() {
            i += 1;
        }
        if let Some(&quote) = input.get(i).filter(|byte| matches!(*byte, b'"' | b'\'')) {
            i += 1;
            while i < input.len() && input[i] != quote {
                i += 1;
            }
            if i < input.len() {
                i += 1;
            }
        } else {
            while i < input.len() && !input[i].is_ascii_whitespace() && input[i] != b'>' {
                i += 1;
            }
        }
    }
    false
}

fn is_event_handler_attr(name: &[u8]) -> bool {
    name.len() > 2
        && name[..2].eq_ignore_ascii_case(b"on")
        && name[2..].iter().all(u8::is_ascii_alphanumeric)
}

fn contains_dangling_event_handler(input: &[u8]) -> bool {
    let mut i = 0;
    while i < input.len() {
        if !input[i].eq_ignore_ascii_case(&b'o') || !matches!(input.get(i + 1), Some(b'n' | b'N')) {
            i += 1;
            continue;
        }
        if i > 0 && !is_attribute_boundary(input[i - 1]) {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < input.len() && input[j].is_ascii_alphabetic() && j - i <= 32 {
            j += 1;
        }
        let name = &input[i..j];
        if is_known_event_handler(name) {
            let mut k = j;
            while k < input.len() && input[k].is_ascii_whitespace() {
                k += 1;
            }
            if input.get(k) == Some(&b'=') {
                return true;
            }
        }
        i = j.max(i + 1);
    }
    false
}

fn is_attribute_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b'/' | b'>' | b';')
}

fn is_known_event_handler(name: &[u8]) -> bool {
    KNOWN_EVENT_HANDLERS
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_xss_payloads() {
        let attacks: &[&[u8]] = &[
            b"<script>alert(1)</script>",
            b"<SCRIPT SRC=//evil.example/x.js></SCRIPT>",
            b"<img src=x onerror=alert('xss')>",
            b"<svg/onload=alert(1)>",
            b"<div onmouseover = alert(1)>",
            b"<a href=\"javascript:alert(1)\">click</a>",
            b"<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>",
            b"\" onmouseover=\"alert(1)",
            b"javascript:alert(1)",
            b"vbscript:msgbox(1)",
            b"data:text/html,<b>x</b>",
            b"java\tscript:alert(1)",
        ];
        for payload in attacks {
            assert!(
                detect_xss(payload),
                "应识别 XSS 载荷: {:?}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn ignores_benign_html_and_text() {
        let benign: &[&[u8]] = &[
            b"hello normal world",
            b"<div class=\"container\">hello</div>",
            b"<p>online=1 onboarding complete</p>",
            b"username=alice&sort=asc",
            b"email: user@example.com",
            b"data:application/json,{\"ok\":true}",
        ];
        for sample in benign {
            assert!(
                !detect_xss(sample),
                "不应误报正常文本: {:?}",
                String::from_utf8_lossy(sample)
            );
        }
    }

    #[test]
    fn handles_arbitrary_bytes_without_panicking() {
        for sample in [
            &b"\xff<scr\x80ipt>"[..],
            &b"<<<<on=="[..],
            &b"<img src='unterminated"[..],
            &b"\x00\x01javascript:"[..],
        ] {
            let _ = detect_xss(sample);
        }
    }
}
