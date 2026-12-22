//! 请求级协议结构检查（基于已解析的请求行与 Header 组合关系）。
//!
//! # 设计原理（Why）
//! - 仅靠单字段字节扫描无法发现 `Content-Length` 与 `Transfer-Encoding` 同时存在、
//!   重复 `Content-Type`、GET/HEAD 携带请求体等跨 Header 的结构性违规；
//! - 在请求头阶段一次性检查已解析的 `HeaderMap`，避免在请求体热路径重复计算。

use galax_plugin_schema::waf::{WafBuiltinMatcher, WafStructuralCheck};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
use http::{HeaderMap, Method};
use pingora::proxy::Session;

use super::rules::{CompiledWaf, WafMatch, make_builtin_match};

/// 扫描请求行与 Header 组合形成的协议结构规则。
pub(crate) fn scan_request_structure(compiled: &CompiledWaf, session: &Session) -> Vec<WafMatch> {
    let request = session.req_header();
    let mut matches = Vec::new();
    for def in compiled.structural_defs() {
        let WafBuiltinMatcher::Structural(check) = def.matcher else {
            continue;
        };
        if !structural_matches(check, &request.method, &request.headers) {
            continue;
        }
        let Some(&target) = def.targets.first() else {
            continue;
        };
        if !compiled.is_excluded_rule(def, target, def.field_name) {
            matches.push(make_builtin_match(def, target, def.field_name));
        }
    }
    matches
}

fn structural_matches(check: WafStructuralCheck, method: &Method, headers: &HeaderMap) -> bool {
    match check {
        WafStructuralCheck::GetHeadWithBody => {
            method_is_get_or_head(method) && has_nonzero_content_length(headers)
        }
        WafStructuralCheck::GetHeadWithTransferEncoding => {
            method_is_get_or_head(method) && headers.contains_key(TRANSFER_ENCODING)
        }
        WafStructuralCheck::MultipleContentType => headers.get_all(CONTENT_TYPE).iter().count() > 1,
    }
}

fn method_is_get_or_head(method: &Method) -> bool {
    method == Method::GET || method == Method::HEAD
}

fn has_nonzero_content_length(headers: &HeaderMap) -> bool {
    headers.get_all(CONTENT_LENGTH).iter().any(|value| {
        let trimmed = value.as_bytes().trim_ascii();
        !trimmed.is_empty() && trimmed != b"0"
    })
}
