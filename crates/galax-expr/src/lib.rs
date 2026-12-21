//! 统一 CEL 风格安全规则表达式引擎与预解析内建函数。
//!
//! # 设计原理（Why）
//! - 按编译前端标准拆分为 `ast`（AST 与阶段契约）、`lexer`（词法分析）、`parser`（递归下降编译）、
//!   `eval`（泛型单态化求值）与 `builtins`（正则/CIDR/时区/HMAC/Base64/JWT 内建函数）；
//! - 单一导出 [`REGEX_SIZE_LIMIT`]，确保表达式正则与路由正则共享同一自动机内存上限。

mod ast;
pub mod builtins;
mod eval;
mod lexer;
mod parser;

/// 正则表达式 NFA 状态机编译内存上限（1 MiB）；DFA 上限统一取其 2 倍。
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;

pub use ast::{
    BoolExpr, ExprContext, ExprPhase, ExprSpec, MAX_EXPR_DEPTH, MAX_EXPR_LEN, ValueExpr,
};
pub use builtins::{
    CompiledCidr, CompiledExprRegex, CompiledTimeRange, constant_time_eq, eval_base64_decode,
    eval_hmac_sha256, eval_jwt_claim,
};
pub use eval::{eval_bool, eval_value};
pub use parser::{
    compile_bool_expr, compile_bool_expr_for_phase, compile_value_expr,
    compile_value_expr_for_phase,
};

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    struct MockCtx;
    impl ExprContext for MockCtx {
        fn method(&self) -> &str {
            "POST"
        }
        fn path(&self) -> &str {
            "/v1/orders"
        }
        fn header(&self, lower_name: &str) -> Cow<'_, str> {
            if lower_name == "x-tenant" {
                Cow::Borrowed("acme")
            } else {
                Cow::Borrowed("")
            }
        }
        fn response_status(&self) -> Cow<'_, str> {
            Cow::Borrowed("503")
        }
    }

    #[test]
    fn concat_and_response_status_evaluate_correctly() {
        let key_expr =
            compile_value_expr(r#"concat(request.header["X-Tenant"], ":", request.path)"#)
                .expect("编译 concat 表达式应成功");
        assert_eq!(eval_value(&key_expr, &MockCtx), "acme:/v1/orders");

        let resp_expr =
            compile_bool_expr(r#"response.status == "503" && starts_with(request.path, "/v1/")"#)
                .expect("编译响应状态表达式应成功");
        assert!(eval_bool(&resp_expr, &MockCtx));
    }

    #[test]
    fn escaped_multibyte_utf8_in_string_literal_does_not_panic() {
        let expr = compile_bool_expr(r#"request.header["X-Note"] == "测试\中文字""#)
            .expect("含多字节 UTF-8 转义字符的表达式必须安全解析");
        assert!(matches!(
            expr,
            BoolExpr::Eq(_, ValueExpr::Literal(ref lit)) if lit == "测试中文字"
        ));
    }

    #[test]
    fn phase_validation_rejects_unavailable_fields_at_compile_time() {
        assert!(
            ExprSpec::new(r#"response.status != "200""#).is_err(),
            "路由匹配阶段必须拒绝 response.*"
        );
        assert!(
            ExprSpec::new(r#"request.client_ip == "10.0.0.1""#).is_err(),
            "路由匹配阶段必须拒绝 request.client_ip"
        );
        assert!(
            compile_bool_expr_for_phase(r#"response.header["X-Foo"] == "bar""#, ExprPhase::Request)
                .is_err(),
            "请求阶段必须拒绝 response.*"
        );
        assert!(
            compile_value_expr_for_phase(r#"response.status"#, ExprPhase::Request).is_err(),
            "请求阶段值表达式必须拒绝 response.*"
        );
        assert!(
            compile_bool_expr_for_phase(r#"request.client_ip == "10.0.0.1""#, ExprPhase::Request)
                .is_ok(),
            "请求阶段允许访问 request.client_ip"
        );
    }

    #[test]
    fn builtin_functions_compile_evaluate_and_collect_headers() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let jwt_header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#);
        let jwt_payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"alice","tenant":{"code":"t-01"}}"#);
        let bearer = format!("Bearer {jwt_header}.{jwt_payload}.sig");
        let expected_sig = eval_hmac_sha256("POST:/v1/orders", "secret-key");

        struct RichCtx {
            bearer: String,
            sig: String,
            now_secs: i64,
        }
        impl ExprContext for RichCtx {
            fn method(&self) -> &str {
                "POST"
            }
            fn path(&self) -> &str {
                "/v1/orders"
            }
            fn client_ip(&self) -> Cow<'_, str> {
                Cow::Borrowed("10.10.1.8")
            }
            fn header(&self, lower_name: &str) -> Cow<'_, str> {
                match lower_name {
                    "authorization" => Cow::Borrowed(&self.bearer),
                    "x-sign" => Cow::Borrowed(&self.sig),
                    "x-encoded" => Cow::Borrowed("Z2FsYXg="),
                    _ => Cow::Borrowed(""),
                }
            }
            fn now_unix_secs(&self) -> Option<i64> {
                Some(self.now_secs)
            }
        }

        // 2026-06-01T02:00:00Z = Asia/Shanghai 10:00
        let ctx = RichCtx {
            bearer,
            sig: expected_sig,
            now_secs: "2026-06-01T02:00:00Z"
                .parse::<jiff::Timestamp>()
                .expect("时间解析失败")
                .as_second(),
        };

        let expr = compile_bool_expr(
            r#"regex_match(request.path, "^/v[0-9]+/orders$")
                && cidr_match(request.client_ip, "10.10.0.0/16")
                && time_in_range("09:00", "18:00", "Asia/Shanghai")
                && hmac_sha256(concat(request.method, ":", request.path), "secret-key") == request.header["X-Sign"]
                && base64_decode(request.header["X-Encoded"]) == "galax"
                && jwt_claim("sub") == "alice"
                && jwt_claim(request.header["Authorization"], "tenant.code") == "t-01""#,
        )
        .expect("组合内建函数表达式编译应成功");
        assert!(eval_bool(&expr, &ctx));

        // 验证单参数 jwt_claim("sub") 自动向路由预解析头表登记 authorization
        let spec = ExprSpec::new(r#"jwt_claim("sub") == "alice""#).expect("路由表达式编译应成功");
        assert_eq!(spec.referenced_request_headers(), vec!["authorization"]);
    }
}
