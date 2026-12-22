//! 请求头/查询/请求体的来源拆分与字段提取（为字段级例外白名单提供精确字段名）。

use galax_model::url_util::percent_decode_bytes_into;
use galax_plugin_schema::waf::WafTarget;
use pingora::proxy::Session;

use super::protocol;
use super::rules::{CompiledWaf, ScanInput, WafMatch};
use super::transform::DecodeMode;

/// 请求体规范化语义分类（按客户端声明的 Content-Type 选择，声明不可信时仍扫描全部字节）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum BodyScanKind {
    #[default]
    Raw,
    Form,
    Json,
}

/// 根据 Content-Type 选择请求体字段拆分方式。
pub(crate) fn select_body_kind(content_type: &str) -> BodyScanKind {
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if crate::is_json_media_type(content_type) {
        BodyScanKind::Json
    } else if media_type.is_empty()
        || media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded")
    {
        BodyScanKind::Form
    } else {
        BodyScanKind::Raw
    }
}

/// 同一来源上下文下的扫描执行器，收敛目标来源与解码语义参数。
struct ScanContext<'a> {
    compiled: &'a CompiledWaf,
    target: WafTarget,
    decode: DecodeMode,
}

impl<'a> ScanContext<'a> {
    fn new(compiled: &'a CompiledWaf, target: WafTarget, decode: DecodeMode) -> Self {
        Self {
            compiled,
            target,
            decode,
        }
    }

    fn scan(&self, field_name: Option<&str>, bytes: &[u8], matches: &mut Vec<WafMatch>) {
        if bytes.is_empty() {
            return;
        }
        let input = ScanInput {
            target: self.target,
            field_name,
            bytes,
            decode: self.decode,
        };
        matches.extend(self.compiled.scan_input(&input));
    }
}

/// 扫描请求行与请求头对应来源（路径、Query、Header、Cookie）。
pub(crate) fn scan_request_head(compiled: &CompiledWaf, session: &Session) -> Vec<WafMatch> {
    let request = session.req_header();
    let mut matches = Vec::new();
    ScanContext::new(compiled, WafTarget::Path, DecodeMode::PercentOnly).scan(
        None,
        request.uri.path().as_bytes(),
        &mut matches,
    );
    if let Some(query) = request.uri.query() {
        scan_form_pairs(compiled, query.as_bytes(), WafTarget::Query, &mut matches);
    }
    let header_ctx = ScanContext::new(compiled, WafTarget::Header, DecodeMode::PercentOnly);
    let cookie_ctx = ScanContext::new(compiled, WafTarget::Cookie, DecodeMode::PercentOnly);
    for (name, value) in request.headers.iter() {
        if name == http::header::COOKIE {
            scan_cookie_header(&cookie_ctx, value.as_bytes(), &mut matches);
        } else {
            header_ctx.scan(Some(name.as_str()), value.as_bytes(), &mut matches);
        }
    }
    matches.extend(protocol::scan_request_structure(compiled, session));
    matches
}

/// 扫描完整请求体的字段/叶子字符串。
pub(crate) fn scan_body(compiled: &CompiledWaf, body: &[u8], kind: BodyScanKind) -> Vec<WafMatch> {
    let mut matches = Vec::new();
    if body.is_empty() {
        return matches;
    }
    match kind {
        BodyScanKind::Json => scan_json_body(compiled, body, &mut matches),
        BodyScanKind::Form => scan_form_body(compiled, body, &mut matches),
        BodyScanKind::Raw => {
            ScanContext::new(compiled, WafTarget::Body, DecodeMode::PercentOnly).scan(
                None,
                body,
                &mut matches,
            );
        }
    }
    matches
}

fn scan_form_pairs(
    compiled: &CompiledWaf,
    raw: &[u8],
    target: WafTarget,
    matches: &mut Vec<WafMatch>,
) {
    let scan_ctx = ScanContext::new(compiled, target, DecodeMode::FormEncoded);
    for pair in raw.split(|byte| *byte == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.iter().position(|byte| *byte == b'=') {
            Some(position) => (&pair[..position], &pair[position + 1..]),
            None => (pair, &[][..]),
        };
        if raw_key.is_empty() && raw_value.is_empty() {
            continue;
        }
        let field_name = decode_field_name(raw_key, true);
        scan_ctx.scan(Some(field_name.as_str()), raw_key, matches);
        if !raw_value.is_empty() {
            scan_ctx.scan(Some(field_name.as_str()), raw_value, matches);
        }
    }
}

fn scan_form_body(compiled: &CompiledWaf, body: &[u8], matches: &mut Vec<WafMatch>) {
    let scan_ctx = ScanContext::new(compiled, WafTarget::Body, DecodeMode::FormEncoded);
    let mut saw_pair = false;
    for pair in body.split(|byte| *byte == b'&') {
        if pair.is_empty() {
            continue;
        }
        saw_pair = true;
        let (raw_key, raw_value) = match pair.iter().position(|byte| *byte == b'=') {
            Some(position) => (&pair[..position], &pair[position + 1..]),
            None => (pair, &[][..]),
        };
        let field_name = decode_field_name(raw_key, true);
        scan_ctx.scan(Some(field_name.as_str()), raw_key, matches);
        if !raw_value.is_empty() {
            scan_ctx.scan(Some(field_name.as_str()), raw_value, matches);
        }
    }
    if !saw_pair {
        scan_ctx.scan(None, body, matches);
    }
}

fn scan_cookie_header(scan_ctx: &ScanContext<'_>, raw: &[u8], matches: &mut Vec<WafMatch>) {
    for pair in raw.split(|byte| *byte == b';') {
        let pair = trim_ascii(pair);
        if pair.is_empty() {
            continue;
        }
        if let Some(position) = pair.iter().position(|byte| *byte == b'=') {
            let key = trim_ascii(&pair[..position]);
            let value = trim_ascii(&pair[position + 1..]);
            let field_name = String::from_utf8_lossy(key);
            scan_ctx.scan(Some(field_name.as_ref()), key, matches);
            if !value.is_empty() {
                scan_ctx.scan(Some(field_name.as_ref()), value, matches);
            }
        } else {
            scan_ctx.scan(None, pair, matches);
        }
    }
}

fn scan_json_body(compiled: &CompiledWaf, body: &[u8], matches: &mut Vec<WafMatch>) {
    let scan_ctx = ScanContext::new(compiled, WafTarget::Body, DecodeMode::JsonEscaped);
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(root) => scan_json_value(&scan_ctx, &root, matches),
        Err(_) => scan_ctx.scan(None, body, matches),
    }
}

/// 迭代遍历 JSON AST，按叶子键名扫描字符串值与键名（避免递归栈溢出）。
fn scan_json_value(
    scan_ctx: &ScanContext<'_>,
    root: &serde_json::Value,
    matches: &mut Vec<WafMatch>,
) {
    let mut stack: Vec<(&serde_json::Value, Option<String>)> = Vec::with_capacity(16);
    stack.push((root, None));
    while let Some((value, field_name)) = stack.pop() {
        match value {
            serde_json::Value::String(text) => {
                scan_ctx.scan(field_name.as_deref(), text.as_bytes(), matches);
            }
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    scan_ctx.scan(Some(key.as_str()), key.as_bytes(), matches);
                    stack.push((child, Some(key.clone())));
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    stack.push((item, field_name.clone()));
                }
            }
            _ => {}
        }
    }
}

fn decode_field_name(raw_key: &[u8], decode_plus: bool) -> String {
    let mut decoded = Vec::with_capacity(raw_key.len());
    if percent_decode_bytes_into(raw_key, decode_plus, &mut decoded) {
        String::from_utf8_lossy(&decoded).into_owned()
    } else {
        String::from_utf8_lossy(raw_key).into_owned()
    }
}

fn trim_ascii(raw: &[u8]) -> &[u8] {
    let start = raw
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(raw.len());
    let end = raw
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    &raw[start..end]
}
