//! 统一 CEL 风格安全规则表达式引擎（零外部依赖，跨路由匹配、限流 Key 提取与规则插件共享）。
//!
//! # 设计原理（Why）
//! - 将词法分析、AST 编译与求值收敛在最底层领域模型 `galax-model` 中，
//!   使 `galax-router`（复杂路由匹配）、`galax-plugin-schema`（配置校验）与
//!   `galax-plugin`（`RuleExpr` 请求/响应改写与 `RateLimit` 动态 Key 提取）共享同一语义，
//!   彻底消除多层重复实现。
//! - 表达式在配置加载期预编译为不可变 AST，并强制限制长度（2048 字符）与最大嵌套深度（32 层），
//!   热路径无动态编译、无递归爆栈风险、微秒级无副作用求值。

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// 单条表达式最大长度限制（防超大输入 DoS）。
pub const MAX_EXPR_LEN: usize = 2048;
/// 表达式 AST 最大嵌套深度（防深层括号触发栈溢出）。
pub const MAX_EXPR_DEPTH: usize = 32;
/// `concat(...)` 最大参数个数上限。
const MAX_CONCAT_ARGS: usize = 16;

/// 表达式求值所需的请求/响应只读视图（由路由层与插件层各自零拷贝实现）。
pub trait ExprContext {
    fn method(&self) -> &str {
        ""
    }
    fn path(&self) -> &str {
        ""
    }
    fn host(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn client_ip(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn header(&self, _lower_name: &str) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn query(&self, _name: &str) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn response_status(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn response_header(&self, _lower_name: &str) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
}

/// 字符串值表达式节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueExpr {
    Literal(String),
    Method,
    Path,
    Host,
    ClientIp,
    Header(String),
    Query(String),
    ResponseStatus,
    ResponseHeader(String),
    Concat(Vec<ValueExpr>),
}

/// 布尔表达式 AST 节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoolExpr {
    Or(Box<BoolExpr>, Box<BoolExpr>),
    And(Box<BoolExpr>, Box<BoolExpr>),
    Not(Box<BoolExpr>),
    Eq(ValueExpr, ValueExpr),
    Ne(ValueExpr, ValueExpr),
    StartsWith(ValueExpr, ValueExpr),
    EndsWith(ValueExpr, ValueExpr),
    Contains(ValueExpr, ValueExpr),
}

/// 预编译布尔表达式契约包装（与 `RegexSpec` 对齐：反序列化期立即编译校验，按原始文本比较与回写）。
#[derive(Debug, Clone)]
pub struct ExprSpec {
    source: String,
    compiled: BoolExpr,
}

impl PartialEq for ExprSpec {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for ExprSpec {}

impl ExprSpec {
    /// 编译规则表达式字符串；语法非法或超出安全限制时返回中文错误。
    pub fn new(source: &str) -> Result<Self, String> {
        let compiled = compile_bool_expr(source)?;
        Ok(Self {
            source: source.to_string(),
            compiled,
        })
    }

    /// 返回原始表达式文本。
    pub fn source(&self) -> &str {
        &self.source
    }

    /// 返回已预编译的布尔 AST。
    pub fn compiled(&self) -> &BoolExpr {
        &self.compiled
    }

    /// 在给定上下文上求值。
    #[inline]
    pub fn matches(&self, ctx: &dyn ExprContext) -> bool {
        eval_bool(&self.compiled, ctx)
    }
}

impl Serialize for ExprSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.source)
    }
}

impl<'de> Deserialize<'de> for ExprSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let source = String::deserialize(deserializer)?;
        Self::new(&source).map_err(serde::de::Error::custom)
    }
}

/// 在给定上下文上求值字符串表达式。
pub fn eval_value<'a>(expr: &'a ValueExpr, ctx: &'a dyn ExprContext) -> Cow<'a, str> {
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
            let mut out = String::new();
            for part in parts {
                out.push_str(eval_value(part, ctx).as_ref());
            }
            Cow::Owned(out)
        }
    }
}

/// 在给定上下文上求值布尔表达式。
pub fn eval_bool(expr: &BoolExpr, ctx: &dyn ExprContext) -> bool {
    match expr {
        BoolExpr::Or(a, b) => eval_bool(a, ctx) || eval_bool(b, ctx),
        BoolExpr::And(a, b) => eval_bool(a, ctx) && eval_bool(b, ctx),
        BoolExpr::Not(inner) => !eval_bool(inner, ctx),
        BoolExpr::Eq(a, b) => eval_value(a, ctx) == eval_value(b, ctx),
        BoolExpr::Ne(a, b) => eval_value(a, ctx) != eval_value(b, ctx),
        BoolExpr::StartsWith(a, b) => eval_value(a, ctx).starts_with(eval_value(b, ctx).as_ref()),
        BoolExpr::EndsWith(a, b) => eval_value(a, ctx).ends_with(eval_value(b, ctx).as_ref()),
        BoolExpr::Contains(a, b) => eval_value(a, ctx).contains(eval_value(b, ctx).as_ref()),
    }
}

/// 将规则表达式文本编译为不可变布尔 AST。
///
/// # Errors
/// 表达式为空、超长、嵌套过深或存在语法/未知变量错误时返回中文错误。
pub fn compile_bool_expr(input: &str) -> Result<BoolExpr, String> {
    let tokens = tokenize_checked(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_or()?;
    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "规则表达式末尾存在未消费的符号: {:?}",
            parser.tokens[parser.pos]
        ));
    }
    Ok(expr)
}

/// 将值提取表达式文本编译为不可变值 AST（用于动态限流 Key 提取等场景）。
///
/// 支持 `request.header["X-Tenant"]`、`request.query["uid"]`、`request.client_ip`、
/// `concat(request.header["X-Tenant"], ":", request.path)` 等写法。
///
/// # Errors
/// 表达式为空、超长、嵌套过深或存在语法/未知变量错误时返回中文错误。
pub fn compile_value_expr(input: &str) -> Result<ValueExpr, String> {
    let tokens = tokenize_checked(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_value()?;
    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "值表达式末尾存在未消费的符号: {:?}",
            parser.tokens[parser.pos]
        ));
    }
    Ok(expr)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Str(String),
    AndAnd,
    OrOr,
    EqEq,
    NotEq,
    Bang,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Comma,
}

fn tokenize_checked(input: &str) -> Result<Vec<Token>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("规则表达式不能为空".to_string());
    }
    if trimmed.len() > MAX_EXPR_LEN {
        return Err(format!(
            "规则表达式长度超出安全上限 ({} > {})",
            trimmed.len(),
            MAX_EXPR_LEN
        ));
    }
    tokenize(trimmed)
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::with_capacity(16);

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                tokens.push(Token::AndAnd);
                i += 2;
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                tokens.push(Token::OrOr);
                i += 2;
            }
            b'=' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Token::EqEq);
                i += 2;
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Token::NotEq);
                i += 2;
            }
            b'!' => {
                tokens.push(Token::Bang);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            b'.' => {
                tokens.push(Token::Dot);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'"' | b'\'' => {
                let quote = b;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        s.push(bytes[i] as char);
                        i += 1;
                    } else if bytes[i] == quote {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        let ch = input[i..]
                            .chars()
                            .next()
                            .ok_or_else(|| "字符串字面量截断".to_string())?;
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("规则表达式中存在未闭合的字符串字面量".to_string());
                }
                tokens.push(Token::Str(s));
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_string()));
            }
            _ => {
                let bad = input[i..].chars().next().unwrap_or('?');
                return Err(format!("规则表达式位置 {i} 包含非法字符: '{bad}'"));
            }
        }
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &Token) -> Result<(), String> {
        match self.next() {
            Some(tok) if tok == expected => Ok(()),
            other => Err(format!("期望符号 {expected:?}，实际得到 {other:?}")),
        }
    }

    fn enter_depth(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(format!("规则表达式嵌套深度超过上限 ({MAX_EXPR_DEPTH})"));
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_or(&mut self) -> Result<BoolExpr, String> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Token::OrOr)) {
            self.next();
            let right = self.parse_and()?;
            left = BoolExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<BoolExpr, String> {
        let mut left = self.parse_unary()?;
        while matches!(self.peek(), Some(Token::AndAnd)) {
            self.next();
            let right = self.parse_unary()?;
            left = BoolExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<BoolExpr, String> {
        if matches!(self.peek(), Some(Token::Bang)) {
            self.enter_depth()?;
            self.next();
            let inner = self.parse_unary()?;
            self.leave_depth();
            return Ok(BoolExpr::Not(Box::new(inner)));
        }
        if matches!(self.peek(), Some(Token::LParen)) {
            self.enter_depth()?;
            self.next();
            let inner = self.parse_or()?;
            self.expect(&Token::RParen)?;
            self.leave_depth();
            return Ok(inner);
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<BoolExpr, String> {
        if let Some(Token::Ident(fn_name)) = self.peek()
            && matches!(self.tokens.get(self.pos + 1), Some(Token::LParen))
            && matches!(fn_name.as_str(), "starts_with" | "ends_with" | "contains")
        {
            let name = fn_name.clone();
            self.pos += 2;
            let arg1 = self.parse_value()?;
            self.expect(&Token::Comma)?;
            let arg2 = self.parse_value()?;
            self.expect(&Token::RParen)?;
            return match name.as_str() {
                "starts_with" => Ok(BoolExpr::StartsWith(arg1, arg2)),
                "ends_with" => Ok(BoolExpr::EndsWith(arg1, arg2)),
                "contains" => Ok(BoolExpr::Contains(arg1, arg2)),
                _ => unreachable!(),
            };
        }

        let left = self.parse_value()?;
        match self.next() {
            Some(Token::EqEq) => {
                let right = self.parse_value()?;
                Ok(BoolExpr::Eq(left, right))
            }
            Some(Token::NotEq) => {
                let right = self.parse_value()?;
                Ok(BoolExpr::Ne(left, right))
            }
            other => Err(format!(
                "比较表达式缺少 == 或 != 运算符，实际得到 {other:?}"
            )),
        }
    }

    fn parse_value(&mut self) -> Result<ValueExpr, String> {
        match self.next().cloned() {
            Some(Token::Str(s)) => Ok(ValueExpr::Literal(s)),
            Some(Token::Ident(fn_name)) if fn_name == "concat" => {
                self.enter_depth()?;
                self.expect(&Token::LParen)?;
                let mut args = Vec::new();
                loop {
                    args.push(self.parse_value()?);
                    if args.len() > MAX_CONCAT_ARGS {
                        return Err(format!("concat 参数数量超出上限 ({MAX_CONCAT_ARGS})"));
                    }
                    if matches!(self.peek(), Some(Token::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                self.leave_depth();
                Ok(ValueExpr::Concat(args))
            }
            Some(Token::Ident(root)) if root == "request" => self.parse_request_field(),
            Some(Token::Ident(root)) if root == "response" => self.parse_response_field(),
            other => Err(format!(
                "期望字符串字面量、concat(...)、request.* 或 response.* 变量，实际得到 {other:?}"
            )),
        }
    }

    fn parse_request_field(&mut self) -> Result<ValueExpr, String> {
        self.expect(&Token::Dot)?;
        let Some(Token::Ident(field)) = self.next().cloned() else {
            return Err("request. 后缺少合法字段名".to_string());
        };
        match field.as_str() {
            "method" => Ok(ValueExpr::Method),
            "path" => Ok(ValueExpr::Path),
            "host" => Ok(ValueExpr::Host),
            "client_ip" => Ok(ValueExpr::ClientIp),
            "header" => {
                self.expect(&Token::LBracket)?;
                let Some(Token::Str(key)) = self.next().cloned() else {
                    return Err("request.header[...] 必须使用字符串键名".to_string());
                };
                self.expect(&Token::RBracket)?;
                Ok(ValueExpr::Header(key.to_ascii_lowercase()))
            }
            "query" => {
                self.expect(&Token::LBracket)?;
                let Some(Token::Str(key)) = self.next().cloned() else {
                    return Err("request.query[...] 必须使用字符串键名".to_string());
                };
                self.expect(&Token::RBracket)?;
                Ok(ValueExpr::Query(key))
            }
            other => Err(format!(
                "不支持的 request 字段: {other}（支持 method / path / host / client_ip / header / query）"
            )),
        }
    }

    fn parse_response_field(&mut self) -> Result<ValueExpr, String> {
        self.expect(&Token::Dot)?;
        let Some(Token::Ident(field)) = self.next().cloned() else {
            return Err("response. 后缺少合法字段名".to_string());
        };
        match field.as_str() {
            "status" => Ok(ValueExpr::ResponseStatus),
            "header" => {
                self.expect(&Token::LBracket)?;
                let Some(Token::Str(key)) = self.next().cloned() else {
                    return Err("response.header[...] 必须使用字符串键名".to_string());
                };
                self.expect(&Token::RBracket)?;
                Ok(ValueExpr::ResponseHeader(key.to_ascii_lowercase()))
            }
            other => Err(format!(
                "不支持的 response 字段: {other}（支持 status / header）"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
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
}
