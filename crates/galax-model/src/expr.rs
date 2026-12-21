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

use crate::expr_builtins::{
    CompiledCidr, CompiledExprRegex, CompiledTimeRange, eval_base64_decode, eval_hmac_sha256,
    eval_jwt_claim,
};

/// 单条表达式最大长度限制（防超大输入 DoS）。
pub const MAX_EXPR_LEN: usize = 2048;
/// 表达式 AST 最大嵌套深度（防深层括号触发栈溢出）。
pub const MAX_EXPR_DEPTH: usize = 32;
/// `concat(...)` 最大参数个数上限。
const MAX_CONCAT_ARGS: usize = 16;

/// 规则表达式求值所处的生命周期阶段，用于在编译期静态拒绝当前阶段不可用的字段。
///
/// # 设计原理（Why）
/// 不同执行阶段可见的请求/响应元数据不同（例如路由匹配阶段尚未解析 `client_ip` 且不存在 `response`）。
/// 将阶段约束前移至编译期，可防止非法字段在运行期由默认实现静默返回空串导致 `!=` 恒真等隐蔽逻辑故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprPhase {
    /// 路由匹配阶段（支持 `request.method` / `path` / `host` / `header` / `query`）。
    RouteMatch,
    /// 请求过滤与限流阶段（支持全部 `request.*`，不支持 `response.*`）。
    Request,
    /// 响应过滤阶段（支持全部 `request.*` 与 `response.*`）。
    Response,
}

impl ExprPhase {
    #[inline]
    fn allows_client_ip(self) -> bool {
        !matches!(self, Self::RouteMatch)
    }

    #[inline]
    fn allows_response(self) -> bool {
        matches!(self, Self::Response)
    }
}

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
    /// 返回当前 Unix 秒时间戳（`None` 表示读取系统当前时间，供 `time_in_range` 单测注入确定性时钟）。
    fn now_unix_secs(&self) -> Option<i64> {
        None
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
    /// `hmac_sha256(message, secret)`：输出小写十六进制 HMAC-SHA256 摘要。
    HmacSha256(Box<ValueExpr>, Box<ValueExpr>),
    /// `base64_decode(value)`：兼容标准与 URL-Safe Base64 解码为 UTF-8 字符串。
    Base64Decode(Box<ValueExpr>),
    /// `jwt_claim(token_expr, claim_path)`：提取 JWT Payload 指定字段（无验签）。
    JwtClaim(Box<ValueExpr>, String),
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
    /// `regex_match(value, "pattern")`：编译期预编译正则匹配。
    RegexMatch(ValueExpr, CompiledExprRegex),
    /// `cidr_match(ip_value, "cidr")`：编译期预解析 IPv4/IPv6 CIDR 网段匹配。
    CidrMatch(ValueExpr, CompiledCidr),
    /// `time_in_range("HH:MM", "HH:MM" [, "IANA/Zone"])`：每日时间窗口判断。
    TimeInRange(CompiledTimeRange),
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
    /// 编译路由匹配阶段规则表达式字符串；语法非法、引用路由阶段不可用字段或超出安全限制时返回中文错误。
    pub fn new(source: &str) -> Result<Self, String> {
        let compiled = compile_bool_expr_for_phase(source, ExprPhase::RouteMatch)?;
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

    /// 收集表达式中引用的全部去重小写请求头名称，供调用方在编译期预解析 `HeaderName`。
    pub fn referenced_request_headers(&self) -> Vec<&str> {
        let mut out = Vec::new();
        collect_bool_request_headers(&self.compiled, &mut out);
        out
    }

    /// 在给定上下文上求值（泛型单态化，零虚表派发开销）。
    #[inline]
    pub fn matches<C: ExprContext + ?Sized>(&self, ctx: &C) -> bool {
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

fn collect_bool_request_headers<'a>(expr: &'a BoolExpr, out: &mut Vec<&'a str>) {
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

/// 将规则表达式文本编译为不可变布尔 AST（允许全阶段字段，等价于 [`ExprPhase::Response`]）。
///
/// # Errors
/// 表达式为空、超长、嵌套过深或存在语法/未知变量错误时返回中文错误。
pub fn compile_bool_expr(input: &str) -> Result<BoolExpr, String> {
    compile_bool_expr_for_phase(input, ExprPhase::Response)
}

/// 按指定生命周期阶段将规则表达式文本编译为不可变布尔 AST。
///
/// # Errors
/// 表达式为空、超长、嵌套过深、存在语法错误或引用了当前 `phase` 不可用字段时返回中文错误。
pub fn compile_bool_expr_for_phase(input: &str, phase: ExprPhase) -> Result<BoolExpr, String> {
    let tokens = tokenize_checked(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
        phase,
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

/// 将值提取表达式文本编译为不可变值 AST（允许全阶段字段，等价于 [`ExprPhase::Response`]）。
///
/// 支持 `request.header["X-Tenant"]`、`request.query["uid"]`、`request.client_ip`、
/// `concat(request.header["X-Tenant"], ":", request.path)` 等写法。
///
/// # Errors
/// 表达式为空、超长、嵌套过深或存在语法/未知变量错误时返回中文错误。
pub fn compile_value_expr(input: &str) -> Result<ValueExpr, String> {
    compile_value_expr_for_phase(input, ExprPhase::Response)
}

/// 按指定生命周期阶段将值提取表达式文本编译为不可变值 AST。
///
/// # Errors
/// 表达式为空、超长、嵌套过深、存在语法错误或引用了当前 `phase` 不可用字段时返回中文错误。
pub fn compile_value_expr_for_phase(input: &str, phase: ExprPhase) -> Result<ValueExpr, String> {
    let tokens = tokenize_checked(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
        phase,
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
                    if bytes[i] == b'\\' {
                        i += 1;
                        let escaped = input[i..]
                            .chars()
                            .next()
                            .ok_or_else(|| "规则表达式字符串字面量转义截断".to_string())?;
                        match escaped {
                            'n' => s.push('\n'),
                            'r' => s.push('\r'),
                            't' => s.push('\t'),
                            other => s.push(other),
                        }
                        i += escaped.len_utf8();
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
    phase: ExprPhase,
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
        {
            match fn_name.as_str() {
                "starts_with" | "ends_with" | "contains" => {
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
                "regex_match" => {
                    self.pos += 2;
                    let target = self.parse_value()?;
                    self.expect(&Token::Comma)?;
                    let pattern = self.expect_string_literal("regex_match 第 2 个参数")?;
                    self.expect(&Token::RParen)?;
                    let compiled = CompiledExprRegex::compile(&pattern)?;
                    return Ok(BoolExpr::RegexMatch(target, compiled));
                }
                "cidr_match" => {
                    self.pos += 2;
                    let target = self.parse_value()?;
                    self.expect(&Token::Comma)?;
                    let cidr_lit = self.expect_string_literal("cidr_match 第 2 个参数")?;
                    self.expect(&Token::RParen)?;
                    let compiled = CompiledCidr::parse(&cidr_lit)?;
                    return Ok(BoolExpr::CidrMatch(target, compiled));
                }
                "time_in_range" => {
                    self.pos += 2;
                    let start = self.expect_string_literal("time_in_range 起始时间")?;
                    self.expect(&Token::Comma)?;
                    let end = self.expect_string_literal("time_in_range 结束时间")?;
                    let tz = if matches!(self.peek(), Some(Token::Comma)) {
                        self.next();
                        Some(self.expect_string_literal("time_in_range 时区参数")?)
                    } else {
                        None
                    };
                    self.expect(&Token::RParen)?;
                    let compiled = CompiledTimeRange::compile(&start, &end, tz.as_deref())?;
                    return Ok(BoolExpr::TimeInRange(compiled));
                }
                _ => {}
            }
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

    fn expect_string_literal(&mut self, label: &str) -> Result<String, String> {
        match self.next().cloned() {
            Some(Token::Str(s)) => Ok(s),
            other => Err(format!("{label}必须是字符串字面量，实际得到 {other:?}")),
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
            Some(Token::Ident(fn_name)) if fn_name == "hmac_sha256" => {
                self.enter_depth()?;
                self.expect(&Token::LParen)?;
                let message = self.parse_value()?;
                self.expect(&Token::Comma)?;
                let secret = self.parse_value()?;
                self.expect(&Token::RParen)?;
                self.leave_depth();
                Ok(ValueExpr::HmacSha256(Box::new(message), Box::new(secret)))
            }
            Some(Token::Ident(fn_name)) if fn_name == "base64_decode" => {
                self.enter_depth()?;
                self.expect(&Token::LParen)?;
                let inner = self.parse_value()?;
                self.expect(&Token::RParen)?;
                self.leave_depth();
                Ok(ValueExpr::Base64Decode(Box::new(inner)))
            }
            Some(Token::Ident(fn_name)) if fn_name == "jwt_claim" => {
                self.enter_depth()?;
                self.expect(&Token::LParen)?;
                let first = self.parse_value()?;
                let (token_expr, claim_path) = if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                    let claim = self.expect_string_literal("jwt_claim 第 2 个参数(claim 名称)")?;
                    (first, claim)
                } else if let ValueExpr::Literal(claim) = first {
                    // 单参数快捷写法 jwt_claim("sub") 默认提取 Authorization 请求头中的 JWT
                    (ValueExpr::Header("authorization".to_string()), claim)
                } else {
                    return Err(
                        "jwt_claim 单参数形式仅支持字符串字面量 claim 名，如 jwt_claim(\"sub\")"
                            .to_string(),
                    );
                };
                if claim_path.trim().is_empty() {
                    return Err("jwt_claim 的 claim 名称不能为空".to_string());
                }
                self.expect(&Token::RParen)?;
                self.leave_depth();
                Ok(ValueExpr::JwtClaim(Box::new(token_expr), claim_path))
            }
            Some(Token::Ident(root)) if root == "request" => self.parse_request_field(),
            Some(Token::Ident(root)) if root == "response" => self.parse_response_field(),
            other => Err(format!(
                "期望字符串字面量、内建函数、request.* 或 response.* 变量，实际得到 {other:?}"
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
            "client_ip" => {
                if !self.phase.allows_client_ip() {
                    return Err("当前路由匹配阶段不支持访问 request.client_ip 字段".to_string());
                }
                Ok(ValueExpr::ClientIp)
            }
            "header" => {
                self.expect(&Token::LBracket)?;
                let Some(Token::Str(key)) = self.next().cloned() else {
                    return Err("request.header[...] 必须使用字符串键名".to_string());
                };
                self.expect(&Token::RBracket)?;
                let normalized = normalize_http_header_key(&key, "request.header")?;
                Ok(ValueExpr::Header(normalized))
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
        if !self.phase.allows_response() {
            return Err("当前请求/路由阶段不支持访问 response.* 字段".to_string());
        }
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
                let normalized = normalize_http_header_key(&key, "response.header")?;
                Ok(ValueExpr::ResponseHeader(normalized))
            }
            other => Err(format!(
                "不支持的 response 字段: {other}（支持 status / header）"
            )),
        }
    }
}

/// 在编译期校验并规范化 HTTP 头名（RFC 7230 token 字符集），避免运行期重复解析非法头名。
fn normalize_http_header_key(raw: &str, scope: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{scope}[...] 键名不能为空"));
    }
    let valid = trimmed.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    });
    if !valid {
        return Err(format!("{scope}[{raw}] 包含非法 HTTP 头名字符"));
    }
    Ok(trimmed.to_ascii_lowercase())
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
