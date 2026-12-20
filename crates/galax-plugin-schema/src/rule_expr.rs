//! RuleExpr 规则表达式插件配置、安全 CEL 风格表达式解析器与纯配置校验。
//!
//! # 设计原理（Why）
//! - 无需重新编译 Rust 二进制或引入重型 Wasm/JS 运行时，即可用接近 CEL 的声明式表达式编写
//!   自定义访问控制与动态请求头改写规则。
//! - 表达式在配置加载期编译为不可变 AST，并强制限制表达式长度（2048 字符）与最大嵌套深度（32 层），
//!   热路径无动态编译、无递归爆栈风险、微秒级无副作用求值。

use http::header::HeaderValue;
use serde::Deserialize;

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// 单条表达式最大长度限制（防超大输入 DoS）。
pub const MAX_EXPR_LEN: usize = 2048;
/// 表达式 AST 最大嵌套深度（防深层括号触发栈溢出）。
pub const MAX_EXPR_DEPTH: usize = 32;

/// RuleExpr 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "RuleExpr",
    title: "规则表达式引擎 (RuleExpr)",
    description: "基于预编译 CEL 风格安全规则表达式执行动态拦截与请求头改写，无需重新编译插件。",
    category: "security",
};

/// RuleExpr 插件顶层配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExprConfig {
    /// 按顺序执行的规则列表（命中首个 Deny 规则立即短路，SetHeader 规则可依次累加生效）。
    pub rules: Vec<RuleExprItem>,
}

/// 单条规则定义：条件表达式 + 命中动作。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExprItem {
    /// CEL 风格布尔表达式，例如 `request.method == "DELETE" && request.header["X-Role"] != "admin"`。
    pub when: String,
    /// 命中条件时执行的动作。
    pub action: RuleExprAction,
}

/// 规则命中动作。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleExprAction {
    /// 短路拦截请求并返回指定 HTTP 状态码与消息体。
    Deny {
        #[serde(default = "default_deny_status")]
        status: u16,
        #[serde(default = "default_deny_message")]
        message: String,
    },
    /// 动态设置或覆盖上游请求头。
    SetHeader { name: String, value: String },
}

fn default_deny_status() -> u16 {
    403
}

fn default_deny_message() -> String {
    "请求被 RuleExpr 规则拦截".to_string()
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

/// 将规则表达式文本编译为不可变布尔 AST。
///
/// # Errors
/// 表达式为空、超长、嵌套过深或存在语法/未知变量错误时返回中文错误。
pub fn compile_bool_expr(input: &str) -> anyhow::Result<BoolExpr> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("规则表达式不能为空");
    }
    if trimmed.len() > MAX_EXPR_LEN {
        anyhow::bail!(
            "规则表达式长度超出安全上限 ({} > {})",
            trimmed.len(),
            MAX_EXPR_LEN
        );
    }
    let tokens = tokenize(trimmed)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_or()?;
    if parser.pos < parser.tokens.len() {
        anyhow::bail!(
            "规则表达式末尾存在未消费的符号: {:?}",
            parser.tokens[parser.pos]
        );
    }
    Ok(expr)
}

fn tokenize(input: &str) -> anyhow::Result<Vec<Token>> {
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
                            .ok_or_else(|| anyhow::anyhow!("字符串字面量截断"))?;
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    anyhow::bail!("规则表达式中存在未闭合的字符串字面量");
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
            _ => anyhow::bail!(
                "规则表达式包含非法字符位置 {i}: '{}'",
                &input[i..i.min(input.len()) + 1]
            ),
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

    fn expect(&mut self, expected: &Token) -> anyhow::Result<()> {
        match self.next() {
            Some(tok) if tok == expected => Ok(()),
            other => anyhow::bail!("期望符号 {expected:?}，实际得到 {other:?}"),
        }
    }

    fn enter_depth(&mut self) -> anyhow::Result<()> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            anyhow::bail!("规则表达式嵌套深度超过上限 ({MAX_EXPR_DEPTH})");
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_or(&mut self) -> anyhow::Result<BoolExpr> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Token::OrOr)) {
            self.next();
            let right = self.parse_and()?;
            left = BoolExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> anyhow::Result<BoolExpr> {
        let mut left = self.parse_unary()?;
        while matches!(self.peek(), Some(Token::AndAnd)) {
            self.next();
            let right = self.parse_unary()?;
            left = BoolExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> anyhow::Result<BoolExpr> {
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

    fn parse_atom(&mut self) -> anyhow::Result<BoolExpr> {
        if let Some(Token::Ident(fn_name)) = self.peek()
            && matches!(self.tokens.get(self.pos + 1), Some(Token::LParen))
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
                other => anyhow::bail!(
                    "不支持的规则函数: {other}（仅支持 starts_with / ends_with / contains）"
                ),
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
            other => anyhow::bail!("比较表达式缺少 == 或 != 运算符，实际得到 {other:?}"),
        }
    }

    fn parse_value(&mut self) -> anyhow::Result<ValueExpr> {
        match self.next().cloned() {
            Some(Token::Str(s)) => Ok(ValueExpr::Literal(s)),
            Some(Token::Ident(root)) if root == "request" => {
                self.expect(&Token::Dot)?;
                let Some(Token::Ident(field)) = self.next().cloned() else {
                    anyhow::bail!("request. 后缺少合法字段名");
                };
                match field.as_str() {
                    "method" => Ok(ValueExpr::Method),
                    "path" => Ok(ValueExpr::Path),
                    "host" => Ok(ValueExpr::Host),
                    "client_ip" => Ok(ValueExpr::ClientIp),
                    "header" => {
                        self.expect(&Token::LBracket)?;
                        let Some(Token::Str(key)) = self.next().cloned() else {
                            anyhow::bail!("request.header[...] 必须使用字符串键名");
                        };
                        self.expect(&Token::RBracket)?;
                        Ok(ValueExpr::Header(key.to_ascii_lowercase()))
                    }
                    "query" => {
                        self.expect(&Token::LBracket)?;
                        let Some(Token::Str(key)) = self.next().cloned() else {
                            anyhow::bail!("request.query[...] 必须使用字符串键名");
                        };
                        self.expect(&Token::RBracket)?;
                        Ok(ValueExpr::Query(key))
                    }
                    other => anyhow::bail!(
                        "不支持的 request 字段: {other}（支持 method / path / host / client_ip / header / query）"
                    ),
                }
            }
            other => anyhow::bail!("期望字符串字面量或 request.* 变量，实际得到 {other:?}"),
        }
    }
}

/// 校验 RuleExpr 插件配置合法性（含全部表达式语法与动作参数校验）。
///
/// # Errors
/// 规则列表为空、任意表达式语法非法、拒绝状态码越界或请求头名/值非法时返回中文错误。
pub fn validate_rule_expr_config(config: &RuleExprConfig) -> anyhow::Result<()> {
    if config.rules.is_empty() {
        anyhow::bail!("RuleExpr rules 不能为空");
    }
    for (idx, rule) in config.rules.iter().enumerate() {
        compile_bool_expr(&rule.when)
            .map_err(|err| anyhow::anyhow!("第 {} 条规则表达式非法: {err}", idx + 1))?;
        match &rule.action {
            RuleExprAction::Deny { status, .. } => {
                if !(400..=599).contains(status) {
                    anyhow::bail!(
                        "第 {} 条规则 Deny status 须在 400..=599 范围内，当前: {status}",
                        idx + 1
                    );
                }
            }
            RuleExprAction::SetHeader { name, value } => {
                parse_header_name(name, "RuleExpr SetHeader 键")?;
                HeaderValue::from_str(value)
                    .map_err(|err| anyhow::anyhow!("RuleExpr SetHeader 值非法 [{value}]: {err}"))?;
            }
        }
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 RuleExpr 插件配置。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: RuleExprConfig = parse_plugin_config(args)?;
    validate_rule_expr_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
