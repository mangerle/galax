use crate::expr::ExprSpec;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 预编译的正则表达式。
#[derive(Debug, Clone)]
pub struct RegexSpec {
    /// 原始正则字符串(用于序列化回写与诊断信息)
    pattern: String,
    /// 已编译的正则
    re: Regex,
}

// 编译后的 Regex 本身没有 PartialEq,相等性以原始 pattern 字符串为准
// (pattern 相同 ⟺ 编译产物语义相同)。这是 RouteDefinition 等上层类型
// derive(PartialEq) 的前提,也是配置 diff(见 crate::store::diff_configs)
// 判断路由是否变更的依据。
impl PartialEq for RegexSpec {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

/// 单个正则表达式模式字符串的最大长度限制(防超长字符消耗内存/CPU)
pub const MAX_REGEX_PATTERN_LEN: usize = 1024;
/// 正则表达式编译状态机内存上限 1MB，复用 `galax_expr::REGEX_SIZE_LIMIT` 单一真理源。
pub use galax_expr::REGEX_SIZE_LIMIT;

impl RegexSpec {
    /// 用正则字符串构造,非法或超出安全限制时返回错误。供测试与编程式构造使用。
    pub fn new(pattern: &str) -> anyhow::Result<Self> {
        if pattern.len() > MAX_REGEX_PATTERN_LEN {
            anyhow::bail!(
                "正则表达式长度超出安全限制 [{} > {} 字符]",
                pattern.len(),
                MAX_REGEX_PATTERN_LEN
            );
        }
        let re = regex::RegexBuilder::new(pattern)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(2 * REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| anyhow::anyhow!("正则表达式编译失败 [{}]: {}", pattern, e))?;
        Ok(Self {
            pattern: pattern.to_string(),
            re,
        })
    }

    /// 判断是否匹配。
    pub fn is_match(&self, actual: &str) -> bool {
        self.re.is_match(actual)
    }

    /// 返回原始正则表达式模式字符串。
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

impl Serialize for RegexSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.pattern)
    }
}

impl<'de> Deserialize<'de> for RegexSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let pattern = String::deserialize(deserializer)?;
        if pattern.len() > MAX_REGEX_PATTERN_LEN {
            return Err(serde::de::Error::custom(format!(
                "正则表达式长度超出安全限制 [{} > {} 字符]",
                pattern.len(),
                MAX_REGEX_PATTERN_LEN
            )));
        }
        let re = regex::RegexBuilder::new(&pattern)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(2 * REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| {
                serde::de::Error::custom(format!("正则表达式编译失败 [{}]: {}", pattern, e))
            })?;
        Ok(Self { pattern, re })
    }
}

/// 单个请求头的值匹配规则。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "match", content = "value", rename_all = "lowercase")]
pub enum HeaderMatch {
    /// 精确相等
    Exact(String),
    /// 前缀匹配
    Prefix(String),
    /// 正则匹配(已预编译)
    Regex(RegexSpec),
}

impl HeaderMatch {
    /// 判断实际请求头值是否匹配本规则。
    pub fn matches(&self, actual: &str) -> bool {
        match self {
            HeaderMatch::Exact(v) => actual == v,
            HeaderMatch::Prefix(v) => actual.starts_with(v),
            HeaderMatch::Regex(re) => re.is_match(actual),
        }
    }
}

/// 路由断言集合,对应 YAML 中 `predicates` 段。
///
/// `deny_unknown_fields`:字段拼错(如 `Path` 大写、`hosts` 复数)不再被
/// serde 静默忽略——host 约束笔误会让路由退化成全 Host 匹配(安全边界扩大),
/// 多余字段直接反序列化报错,把静默失效升级为显式失败。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct Predicates {
    /// 路径模式列表,例如 `["/api/v1/**", "/api/v2/**"]`,多条 OR。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<String>>,
    /// HTTP 方法列表,例如 `["GET", "POST"]`,多条 OR,大小写不敏感。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<Vec<String>>,
    /// 请求头匹配映射,键为请求头名,值为匹配规则;多个键值对 AND。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<HashMap<String, HeaderMatch>>,
    /// 域名匹配列表，例如 `["api.example.com", "*.example.com"]`，多条 OR。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Vec<String>>,
    /// 查询参数匹配映射，键为参数名，值为匹配规则；多个键值对 AND。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<HashMap<String, HeaderMatch>>,
    /// CEL 风格复杂路由匹配表达式（在反序列化期预编译，热路径零分配求值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<ExprSpec>,
}

/// 通配符域名后缀匹配:`*.example.com` 匹配 `api.example.com`,不匹配 `example.com`。
///
/// 点号边界(防 `notexample.com` 误命中 `*.example.com`)+ 大小写不敏感(DNS 规范)。
/// 供路由 Host 断言与 TLS SNI 证书查找共用,杜绝两处通配符逻辑分叉。
/// 不含全局通配 `*` 与精确匹配,由调用方各自处理。
pub fn matches_wildcard_suffix(pattern: &str, host: &str) -> bool {
    let Some(suffix) = pattern.strip_prefix("*.") else {
        return false;
    };
    // 通配符仅匹配单个 label(RFC 6125): *.example.com 匹配 a.example.com,
    // 不匹配 a.b.example.com(多级)、example.com(空 label)与 .example.com
    // (空 label 前导点,host[0]=='.' 时旧的 len>n 检查无法拦截)。
    let n = suffix.len();
    if host.len() <= n + 1 // 至少一个 label 字符
        || !host.as_bytes()[host.len() - n..].eq_ignore_ascii_case(suffix.as_bytes())
        || host.as_bytes()[host.len() - n - 1] != b'.'
    {
        return false;
    }
    // label(后缀之前的段)内不得再含 '.',拒绝多级后缀匹配
    !host.as_bytes()[..host.len() - n - 1].contains(&b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 谓词字段笔误(如 `Path` 大写、`hosts` 复数)在加 `deny_unknown_fields` 前
    /// 会被 serde 静默忽略:host 约束笔误会让路由退化成全 Host 匹配(安全边界扩大)。
    /// 现在多余字段直接反序列化报错,把静默失效升级为显式失败。
    #[test]
    fn test_predicates_reject_unknown_fields() {
        // 用 serde_json 测试(galax-model 不引入 yaml_serde 依赖,见 dynamic.rs 说明)
        let err = serde_json::from_str::<Predicates>(r#"{"Path": ["/user/**"]}"#)
            .expect_err("未知字段 Path(大写)必须报错,不能静默忽略");
        assert!(
            format!("{err}").contains("unknown field"),
            "错误信息应指明未知字段,实际: {err}"
        );

        let err = serde_json::from_str::<Predicates>(r#"{"hosts": ["api.example.com"]}"#)
            .expect_err("拼错的 hosts(复数)字段必须报错,不能静默忽略");
        assert!(format!("{err}").contains("unknown field"));
    }

    /// 回归:通配后缀不得匹配空 label 主机(.example.com)。
    #[test]
    fn test_wildcard_suffix_rejects_empty_label() {
        assert!(matches_wildcard_suffix("*.example.com", "a.example.com"));
        assert!(!matches_wildcard_suffix("*.example.com", "example.com"));
        // 旧实现 host[0]=='.' 时漏检,此处锁定修复
        assert!(
            !matches_wildcard_suffix("*.example.com", ".example.com"),
            "空 label 前导点主机不得命中通配后缀"
        );
        assert!(!matches_wildcard_suffix("*.example.com", "a.b.example.com"));
        assert!(!matches_wildcard_suffix("*.example.com", "notexample.com"));
    }

    /// 回归:超长正则表达式必须被拒绝(防 ReDoS 与超长内存消耗)。
    #[test]
    fn test_regex_spec_rejects_oversized_pattern() {
        let oversized = "a".repeat(MAX_REGEX_PATTERN_LEN + 1);
        let err = RegexSpec::new(&oversized).expect_err("超长正则构造必须报错");
        assert!(format!("{err}").contains("超出安全限制"));

        let json_str = format!(r#""{}""#, oversized);
        let err =
            serde_json::from_str::<RegexSpec>(&json_str).expect_err("超长正则反序列化必须报错");
        assert!(format!("{err}").contains("超出安全限制"));
    }

    /// 验证 HeaderMatch 的 internally tagged 形态:match 标签 + value 内容,三者写法对齐。
    #[test]
    fn test_header_match_deserialize() {
        let json = r#"{"header":{
            "x-test":{"match":"exact","value":"ss"},
            "x-gray":{"match":"prefix","value":"ssss"},
            "x-version":{"match":"regex","value":"^v\\d+$"}
        }}"#;
        let preds: Predicates = serde_json::from_str(json).unwrap();
        let headers = preds.header.unwrap();
        assert!(matches!(headers.get("x-test"), Some(HeaderMatch::Exact(_))));
        assert!(matches!(
            headers.get("x-gray"),
            Some(HeaderMatch::Prefix(_))
        ));
        assert!(matches!(
            headers.get("x-version"),
            Some(HeaderMatch::Regex(_))
        ));

        // 匹配行为
        assert!(headers["x-test"].matches("ss"));
        assert!(!headers["x-test"].matches("ss2"));
        assert!(headers["x-gray"].matches("ssss123"));
        assert!(headers["x-version"].matches("v1"));
        assert!(!headers["x-version"].matches("vX"));
    }

    /// 非法正则在反序列化时即被拒绝,不会延迟到路由构建或请求期。
    #[test]
    fn test_invalid_regex_rejected_at_deserialize() {
        let json = r#"{"header":{"X-Bad":{"match":"regex","value":"[invalid"}}}"#;
        let result: Result<Predicates, _> = serde_json::from_str(json);
        assert!(result.is_err(), "非法正则应在反序列化时被拒绝");
    }
}
