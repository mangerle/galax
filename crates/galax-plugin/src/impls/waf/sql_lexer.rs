//! 纯 Rust SQL 注入词法检测引擎。
//!
//! # 设计原理（Why）
//! - 正则匹配易被注释、空白与关键字变形绕过，也容易产生回溯与误报；词法分析把输入切分为
//!   关键字、数字、引号、运算符与注释记号，再以结构化签名判断注入语义；
//! - 注释在词法层跳过并对 MySQL `/*!50000...*/` 版本注释展开内容，天然覆盖
//!   `UNION/**/SELECT`、`/*!50000UNION*/ SELECT` 等绕过；
//! - 引号按独立记号处理，兼容 `admin' OR 1=1 --` 这类未闭合引号打破外层 SQL 字符串的常见注入。
//!
//! 实现保持线性时间与无回溯，适合不可信请求字节流。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keyword {
    Select,
    Union,
    All,
    Distinct,
    Where,
    From,
    Or,
    And,
    Drop,
    Table,
    Insert,
    Update,
    Delete,
    Create,
    Alter,
    Truncate,
    Declare,
    Shutdown,
    Exec,
    Execute,
    Waitfor,
    Delay,
    Sleep,
    Benchmark,
    LoadFile,
    Into,
    Outfile,
    Dumpfile,
    True,
    False,
    Null,
    Like,
    Is,
    XpCmdshell,
    StoredProc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    Keyword(Keyword),
    Number,
    Ident,
    Quote,
    Operator(char),
    Comment,
}

/// 检测输入视图是否包含 SQL 注入特征。
///
/// 返回 `true` 表示命名词法级注入签名（联合查询、布尔恒真、引号注释截断、堆叠语句、
/// 延时/文件/命令执行函数等）；普通业务文本与完整 SELECT 语句本身不触发。
pub(crate) fn detect_sqli(input: &[u8]) -> bool {
    if input.is_empty() {
        return false;
    }
    let tokens = tokenize(input);
    if tokens.is_empty() {
        return false;
    }
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Keyword(Keyword::Union) => {
                if union_followed_by_select(&tokens, index + 1) {
                    return true;
                }
            }
            Token::Operator(';') => {
                if next_non_comment(&tokens, index + 1)
                    .is_some_and(|(_, next)| is_stacked_statement_keyword(next))
                {
                    return true;
                }
            }
            Token::Keyword(Keyword::Or | Keyword::And) => {
                if is_boolean_tautology(&tokens, index + 1) {
                    return true;
                }
            }
            Token::Quote => {
                if matches!(tokens.get(index + 1), Some(Token::Comment)) {
                    return true;
                }
            }
            Token::Keyword(Keyword::Exec | Keyword::Execute) => {
                if next_skipping_parens(&tokens, index + 1).is_some_and(|(_, next)| {
                    matches!(
                        next,
                        Token::Keyword(Keyword::StoredProc | Keyword::XpCmdshell)
                    )
                }) {
                    return true;
                }
            }
            Token::Keyword(Keyword::Waitfor) => {
                if next_non_comment(&tokens, index + 1)
                    .is_some_and(|(_, next)| matches!(next, Token::Keyword(Keyword::Delay)))
                {
                    return true;
                }
            }
            Token::Keyword(Keyword::Sleep | Keyword::Benchmark) => {
                if function_call_has_operand(&tokens, index + 1) {
                    return true;
                }
            }
            Token::Keyword(Keyword::LoadFile) => {
                if let Some((_, arg)) = next_after_call_paren(&tokens, index + 1)
                    && matches!(arg, Token::Quote | Token::Ident | Token::Number)
                {
                    return true;
                }
            }
            Token::Keyword(Keyword::Into) => {
                if next_non_comment(&tokens, index + 1).is_some_and(|(_, next)| {
                    matches!(next, Token::Keyword(Keyword::Outfile | Keyword::Dumpfile))
                }) {
                    return true;
                }
            }
            Token::Keyword(Keyword::XpCmdshell) => return true,
            _ => {}
        }
    }
    false
}

fn tokenize(input: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::with_capacity(input.len().min(256));
    tokenize_into(input, &mut tokens, 0);
    tokens
}

fn tokenize_into(input: &[u8], tokens: &mut Vec<Token>, depth: u8) {
    let mut i = 0;
    while i < input.len() {
        let byte = input[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'-' && input.get(i + 1) == Some(&b'-') && is_comment_tail(input.get(i + 2)) {
            tokens.push(Token::Comment);
            i += 2;
            while i < input.len() && !matches!(input[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if byte == b'#' {
            tokens.push(Token::Comment);
            i += 1;
            while i < input.len() && !matches!(input[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if byte == b'/' && input.get(i + 1) == Some(&b'*') {
            if let Some(rel_end) = find_subslice(&input[i + 2..], b"*/") {
                let end = i + 2 + rel_end;
                if input.get(i + 2) == Some(&b'!') && depth < 2 {
                    let mut inner_start = i + 3;
                    while inner_start < end && input[inner_start].is_ascii_digit() {
                        inner_start += 1;
                    }
                    tokenize_into(&input[inner_start..end], tokens, depth + 1);
                } else if input.get(i + 2) != Some(&b'!') {
                    tokens.push(Token::Comment);
                } else {
                    // 嵌套层数超限的版本注释按普通注释截断，避免绕过词法展开。
                    tokens.push(Token::Comment);
                }
                i = end + 2;
                continue;
            }
            tokens.push(Token::Comment);
            break;
        }
        if matches!(byte, b'\'' | b'"' | b'`') {
            tokens.push(Token::Quote);
            i += 1;
            continue;
        }
        if byte.is_ascii_digit() {
            i += 1;
            while i < input.len() && input[i].is_ascii_digit() {
                i += 1;
            }
            if i < input.len()
                && input[i] == b'.'
                && input.get(i + 1).is_some_and(u8::is_ascii_digit)
            {
                i += 1;
                while i < input.len() && input[i].is_ascii_digit() {
                    i += 1;
                }
            }
            tokens.push(Token::Number);
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = i;
            i += 1;
            while i < input.len()
                && (input[i].is_ascii_alphanumeric() || matches!(input[i], b'_' | b'$'))
            {
                i += 1;
            }
            let word = &input[start..i];
            tokens.push(classify_word(word));
            continue;
        }
        if matches!(byte, b'=' | b';' | b'(' | b')') {
            tokens.push(Token::Operator(byte as char));
        }
        i += 1;
    }
}

fn is_comment_tail(tail: Option<&u8>) -> bool {
    tail.is_none_or(|byte| byte.is_ascii_whitespace() || *byte == 0)
}

fn classify_word(word: &[u8]) -> Token {
    if word.eq_ignore_ascii_case(b"xp_cmdshell") {
        return Token::Keyword(Keyword::XpCmdshell);
    }
    if word.len() > 3
        && (word[..3].eq_ignore_ascii_case(b"xp_") || word[..3].eq_ignore_ascii_case(b"sp_"))
    {
        return Token::Keyword(Keyword::StoredProc);
    }
    let keyword = [
        (b"select".as_slice(), Keyword::Select),
        (b"union".as_slice(), Keyword::Union),
        (b"all".as_slice(), Keyword::All),
        (b"distinct".as_slice(), Keyword::Distinct),
        (b"where".as_slice(), Keyword::Where),
        (b"from".as_slice(), Keyword::From),
        (b"or".as_slice(), Keyword::Or),
        (b"and".as_slice(), Keyword::And),
        (b"drop".as_slice(), Keyword::Drop),
        (b"table".as_slice(), Keyword::Table),
        (b"insert".as_slice(), Keyword::Insert),
        (b"update".as_slice(), Keyword::Update),
        (b"delete".as_slice(), Keyword::Delete),
        (b"create".as_slice(), Keyword::Create),
        (b"alter".as_slice(), Keyword::Alter),
        (b"truncate".as_slice(), Keyword::Truncate),
        (b"declare".as_slice(), Keyword::Declare),
        (b"shutdown".as_slice(), Keyword::Shutdown),
        (b"exec".as_slice(), Keyword::Exec),
        (b"execute".as_slice(), Keyword::Execute),
        (b"waitfor".as_slice(), Keyword::Waitfor),
        (b"delay".as_slice(), Keyword::Delay),
        (b"sleep".as_slice(), Keyword::Sleep),
        (b"benchmark".as_slice(), Keyword::Benchmark),
        (b"load_file".as_slice(), Keyword::LoadFile),
        (b"into".as_slice(), Keyword::Into),
        (b"outfile".as_slice(), Keyword::Outfile),
        (b"dumpfile".as_slice(), Keyword::Dumpfile),
        (b"true".as_slice(), Keyword::True),
        (b"false".as_slice(), Keyword::False),
        (b"null".as_slice(), Keyword::Null),
        (b"like".as_slice(), Keyword::Like),
        (b"is".as_slice(), Keyword::Is),
    ];
    keyword
        .iter()
        .find(|(name, _)| word.eq_ignore_ascii_case(name))
        .map_or(Token::Ident, |(_, keyword)| Token::Keyword(*keyword))
}

fn next_non_comment(tokens: &[Token], mut index: usize) -> Option<(usize, Token)> {
    while let Some(&token) = tokens.get(index) {
        if token != Token::Comment {
            return Some((index, token));
        }
        index += 1;
    }
    None
}

fn union_followed_by_select(tokens: &[Token], mut index: usize) -> bool {
    while let Some(&token) = tokens.get(index) {
        match token {
            Token::Comment
            | Token::Operator('(')
            | Token::Operator(')')
            | Token::Keyword(Keyword::All | Keyword::Distinct) => {
                index += 1;
            }
            Token::Keyword(Keyword::Select) => return true,
            _ => return false,
        }
    }
    false
}

fn is_stacked_statement_keyword(token: Token) -> bool {
    matches!(
        token,
        Token::Keyword(
            Keyword::Select
                | Keyword::Drop
                | Keyword::Delete
                | Keyword::Insert
                | Keyword::Update
                | Keyword::Exec
                | Keyword::Execute
                | Keyword::Create
                | Keyword::Alter
                | Keyword::Truncate
                | Keyword::Declare
                | Keyword::Shutdown
        )
    )
}

fn is_boolean_tautology(tokens: &[Token], start: usize) -> bool {
    let Some((pos, token)) = next_skipping_quotes(tokens, start) else {
        return false;
    };
    if matches!(token, Token::Keyword(Keyword::True | Keyword::False)) {
        return true;
    }
    let Some(after_left) = consume_operand(tokens, pos) else {
        return false;
    };
    let Some((op_pos, op)) = next_non_comment(tokens, after_left) else {
        return false;
    };
    let is_comparison = matches!(op, Token::Operator('='))
        || matches!(op, Token::Keyword(Keyword::Like | Keyword::Is));
    if !is_comparison {
        return false;
    }
    let Some((right_pos, _)) = next_skipping_quotes(tokens, op_pos + 1) else {
        return false;
    };
    consume_operand(tokens, right_pos).is_some()
}

fn consume_operand(tokens: &[Token], start: usize) -> Option<usize> {
    let (pos, token) = next_skipping_quotes(tokens, start)?;
    match token {
        Token::Number | Token::Ident => Some(skip_quotes_and_parens(tokens, pos + 1)),
        _ => None,
    }
}

fn next_skipping_quotes(tokens: &[Token], mut index: usize) -> Option<(usize, Token)> {
    while let Some(&token) = tokens.get(index) {
        match token {
            Token::Comment | Token::Quote | Token::Operator('(') | Token::Operator(')') => {
                index += 1;
            }
            _ => return Some((index, token)),
        }
    }
    None
}

fn skip_quotes_and_parens(tokens: &[Token], mut index: usize) -> usize {
    while let Some(&token) = tokens.get(index) {
        match token {
            Token::Comment | Token::Quote | Token::Operator(')') => index += 1,
            _ => break,
        }
    }
    index
}

fn next_skipping_parens(tokens: &[Token], start: usize) -> Option<(usize, Token)> {
    let mut index = start;
    while let Some(&token) = tokens.get(index) {
        match token {
            Token::Comment | Token::Operator('(') | Token::Operator(')') => index += 1,
            _ => return Some((index, token)),
        }
    }
    None
}

fn function_call_has_operand(tokens: &[Token], start: usize) -> bool {
    let Some((after_open, token)) = next_non_comment(tokens, start) else {
        return false;
    };
    if token != Token::Operator('(') {
        return false;
    }
    next_non_comment(tokens, after_open + 1)
        .is_some_and(|(_, arg)| matches!(arg, Token::Number | Token::Quote | Token::Ident))
}

fn next_after_call_paren(tokens: &[Token], start: usize) -> Option<(usize, Token)> {
    let (open_pos, open) = next_non_comment(tokens, start)?;
    if open != Token::Operator('(') {
        return None;
    }
    next_non_comment(tokens, open_pos + 1)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_sqli_payloads() {
        let attacks: &[&[u8]] = &[
            b"admin' OR 1=1 --",
            b"' OR '1'='1",
            b"1 UNION SELECT username, password FROM users",
            b"1 union/**/select 1,2,3",
            b"1 UNION(SELECT 1)",
            b"1/*!50000UNION*/ SELECT 1",
            b"; DROP TABLE users",
            b"admin'/*comment*/OR 1=1",
            b"exec xp_cmdshell 'whoami'",
            b"1; WAITFOR DELAY '0:0:5'",
            b"1 AND SLEEP(5)",
            b"1 AND BENCHMARK(1000000, MD5('a'))",
            b"1 INTO OUTFILE '/tmp/x'",
            b"1 AND LOAD_FILE('/etc/passwd')",
            b"admin'--",
            b"' OR TRUE--",
            b"1 OR 2=2",
        ];
        for payload in attacks {
            assert!(
                detect_sqli(payload),
                "应识别 SQL 注入载荷: {:?}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn ignores_benign_sql_like_text() {
        let benign: &[&[u8]] = &[
            b"SELECT * FROM users WHERE id = 1",
            b"hello normal world",
            b"version=1.2.3&query=apple",
            b"user@example.com",
            b"don't stop believing",
            b"I need sleep 5 minutes",
            b"data:text/plain;base64,SGVsbG8=",
        ];
        for sample in benign {
            assert!(
                !detect_sqli(sample),
                "不应误报正常文本: {:?}",
                String::from_utf8_lossy(sample)
            );
        }
    }

    #[test]
    fn handles_arbitrary_bytes_without_panicking() {
        for sample in [
            &b"\xff\xfe'union\x80select"[..],
            &b"\x00\x00;drop table"[..],
            &b"/*!999999999999"[..],
            &b"\x80\x81\x82"[..],
        ] {
            let _ = detect_sqli(sample);
        }
    }
}
