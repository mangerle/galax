//! 规则表达式求值器与引用头收集器（泛型单态化，常见比较零堆分配）。

use std::borrow::Cow;

use crate::ast::{BoolExpr, ExprContext, ValueExpr};
use crate::builtins::{eval_base64_decode, eval_hmac_sha256, eval_jwt_claim};

/// 在给定上下文上求值字符串表达式（泛型单态化，零虚表派发开销）。
pub fn eval_value<'a, C: ExprContext + ?Sized>(expr: &'a ValueExpr, ctx: &'a C) -> Cow<'a, str> {
    match expr {
        ValueExpr::Literal(s) => Cow::Borrowed(s.as_str()),
        ValueExpr::Method => Cow::Borrowed(ctx.method()),
        ValueExpr::Path => Cow::Borrowed(ctx.path()),
        ValueExpr::Host => ctx.host(),
        ValueExpr::ClientIp => ctx.client_ip(),
        ValueExpr::Header(lower_name) => ctx.header(lower_name),
        ValueExpr::Query(name) => ctx.query(name),
        ValueExpr::ResponseStatus => ctx.response_status(),
        ValueExpr::ResponseHeader(lower_name) => ctx.response_header(lower_name),
        ValueExpr::Concat(parts) => {
            let mut out = String::with_capacity(parts.len().saturating_mul(8));
            for part in parts {
                out.push_str(eval_value(part, ctx).as_ref());
            }
            Cow::Owned(out)
        }
        ValueExpr::HmacSha256(msg, secret) => {
            let msg_val = eval_value(msg, ctx);
            let secret_val = eval_value(secret, ctx);
            Cow::Owned(eval_hmac_sha256(msg_val.as_ref(), secret_val.as_ref()))
        }
        ValueExpr::Base64Decode(inner) => {
            let raw = eval_value(inner, ctx);
            Cow::Owned(eval_base64_decode(raw.as_ref()))
        }
        ValueExpr::JwtClaim(token_expr, claim_path) => {
            let token = eval_value(token_expr, ctx);
            Cow::Owned(eval_jwt_claim(token.as_ref(), claim_path))
        }
    }
}

fn eval_cmp<C>(a: &ValueExpr, b: &ValueExpr, ctx: &C, pred: impl FnOnce(&str, &str) -> bool) -> bool
where
    C: ExprContext + ?Sized,
{
    pred(eval_value(a, ctx).as_ref(), eval_value(b, ctx).as_ref())
}

/// 在给定上下文上求值布尔表达式（泛型单态化，常见字面量比较全程零堆分配）。
pub fn eval_bool<C: ExprContext + ?Sized>(expr: &BoolExpr, ctx: &C) -> bool {
    match expr {
        BoolExpr::Or(a, b) => eval_bool(a, ctx) || eval_bool(b, ctx),
        BoolExpr::And(a, b) => eval_bool(a, ctx) && eval_bool(b, ctx),
        BoolExpr::Not(inner) => !eval_bool(inner, ctx),
        BoolExpr::Eq(a, b) => eval_cmp(a, b, ctx, |lhs, rhs| lhs == rhs),
        BoolExpr::Ne(a, b) => eval_cmp(a, b, ctx, |lhs, rhs| lhs != rhs),
        BoolExpr::StartsWith(a, b) => eval_cmp(a, b, ctx, |lhs, rhs| lhs.starts_with(rhs)),
        BoolExpr::EndsWith(a, b) => eval_cmp(a, b, ctx, |lhs, rhs| lhs.ends_with(rhs)),
        BoolExpr::Contains(a, b) => eval_cmp(a, b, ctx, |lhs, rhs| lhs.contains(rhs)),
        BoolExpr::RegexMatch(val, re) => re.is_match(eval_value(val, ctx).as_ref()),
        BoolExpr::CidrMatch(val, cidr) => cidr.matches_ip_str(eval_value(val, ctx).as_ref()),
        BoolExpr::TimeInRange(range) => range.contains_unix_secs(ctx.now_unix_secs()),
    }
}

pub(crate) fn collect_bool_request_headers<'a>(expr: &'a BoolExpr, out: &mut Vec<&'a str>) {
    match expr {
        BoolExpr::Or(a, b) | BoolExpr::And(a, b) => {
            collect_bool_request_headers(a, out);
            collect_bool_request_headers(b, out);
        }
        BoolExpr::Not(inner) => collect_bool_request_headers(inner, out),
        BoolExpr::Eq(a, b)
        | BoolExpr::Ne(a, b)
        | BoolExpr::StartsWith(a, b)
        | BoolExpr::EndsWith(a, b)
        | BoolExpr::Contains(a, b) => {
            collect_value_request_headers(a, out);
            collect_value_request_headers(b, out);
        }
        BoolExpr::RegexMatch(val, _) | BoolExpr::CidrMatch(val, _) => {
            collect_value_request_headers(val, out);
        }
        BoolExpr::TimeInRange(_) => {}
    }
}

fn collect_value_request_headers<'a>(expr: &'a ValueExpr, out: &mut Vec<&'a str>) {
    match expr {
        ValueExpr::Header(lower_name) => {
            if !out.contains(&lower_name.as_str()) {
                out.push(lower_name.as_str());
            }
        }
        ValueExpr::Concat(parts) => {
            for part in parts {
                collect_value_request_headers(part, out);
            }
        }
        ValueExpr::HmacSha256(a, b) => {
            collect_value_request_headers(a, out);
            collect_value_request_headers(b, out);
        }
        ValueExpr::Base64Decode(inner) | ValueExpr::JwtClaim(inner, _) => {
            collect_value_request_headers(inner, out);
        }
        _ => {}
    }
}
