//! 规则表达式递归下降语法分析器与编译入口。

use crate::ast::{BoolExpr, ExprPhase, MAX_EXPR_DEPTH, ValueExpr};
use crate::builtins::{CompiledCidr, CompiledExprRegex, CompiledTimeRange};
use crate::lexer::{Token, tokenize_checked};

/// `concat(...)` 最大参数个数上限。
const MAX_CONCAT_ARGS: usize = 16;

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

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
    phase: ExprPhase,
}

impl Parser<'_> {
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
