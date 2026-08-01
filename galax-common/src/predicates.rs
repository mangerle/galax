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

impl RegexSpec {
    /// 用正则字符串构造,非法时返回错误。供测试与编程式构造使用。
    pub fn new(pattern: &str) -> anyhow::Result<Self> {
        let re = Regex::new(pattern)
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
        let re = Regex::new(&pattern).map_err(|e| {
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    // 不匹配 a.b.example.com(多级)与 example.com(空 label)。
    let n = suffix.len();
    if host.len() <= n
        || !host.as_bytes()[host.len() - n..].eq_ignore_ascii_case(suffix.as_bytes())
        || host.as_bytes()[host.len() - n - 1] != b'.'
    {
        return false;
    }
    // label(后缀之前的段)内不得再含 '.',拒绝多级后缀匹配
    !host.as_bytes()[..host.len() - n - 1].contains(&b'.')
}
