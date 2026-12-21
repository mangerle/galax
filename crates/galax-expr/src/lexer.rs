//! 规则表达式词法分析器（支持 UTF-8 转义字面量与长度上限校验）。

use crate::ast::MAX_EXPR_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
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

pub(crate) fn tokenize_checked(input: &str) -> Result<Vec<Token>, String> {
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
