use std::collections::HashMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// 路由断言集合,对应 YAML 中 `predicates` 段。
///
/// 采用结构化字段而非 `Vec<枚举>`,使配置更紧凑、YAML 原生:
/// - `Path`:路径模式列表,多条之间为 **OR**(命中任一即匹配,由 matchit 树承载);
/// - `Method`:HTTP 方法列表,多条之间为 **OR**(请求方法命中任一即通过,大小写不敏感);
/// - `Header`:请求头匹配映射,多个键值对之间为 **AND**(全部满足才通过),
///   每个头的值匹配方式支持精确 / 前缀 / 正则(见 [`HeaderMatch`])。
///
/// 各字段均可省略,省略表示不约束该维度。
///
/// 配置态与运行态合一:正则在反序列化时即由 [`RegexSpec`] 预编译,
/// 因此 [`Predicates`] 同时作为配置模型与运行时匹配结构,无需额外编译阶段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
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
}

/// 预编译的正则表达式。
///
/// 在配置反序列化时即编译,非法正则在配置加载阶段(`parse_yaml`)暴露,
/// 而非延迟到路由构建或请求期。序列化时回写原始 pattern,便于配置回写与诊断。
#[derive(Debug, Clone)]
pub struct RegexSpec {
    /// 原始正则字符串(用于序列化回写与诊断信息)
    pattern: String,
    /// 已编译的正则
    re: Regex,
}

impl RegexSpec {
    /// 用正则字符串构造,非法时返回错误。供测试与编程式构造使用。
    pub fn new(pattern: &str) -> anyhow::Result<Self> {
        let re = Regex::new(pattern)
            .map_err(|e| anyhow::anyhow!("请求头正则编译失败 [{}]: {}", pattern, e))?;
        Ok(Self {
            pattern: pattern.to_string(),
            re,
        })
    }

    /// 判断是否匹配。
    pub fn is_match(&self, actual: &str) -> bool {
        self.re.is_match(actual)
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
            serde::de::Error::custom(format!("请求头正则编译失败 [{}]: {}", pattern, e))
        })?;
        Ok(Self { pattern, re })
    }
}

/// 单个请求头的值匹配规则。
///
/// 配置态与运行态合一:`Regex` 变体在反序列化时即由 [`RegexSpec`] 预编译。
///
/// YAML 形态(internally tagged,`match` 标签 + `value` 内容,三者写法对齐):
/// ```yaml
/// x-test:    { match: exact,  value: "ss" }
/// x-gray:    { match: prefix, value: "ssss" }
/// x-version: { match: regex,  value: "^v\\d+$" }
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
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
