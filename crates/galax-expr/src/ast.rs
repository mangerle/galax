//! 规则表达式 AST、生命周期阶段约束与求值上下文契约。

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::builtins::{CompiledCidr, CompiledExprRegex, CompiledTimeRange};
use crate::eval::{collect_bool_request_headers, eval_bool};
use crate::parser::compile_bool_expr_for_phase;

/// 单条表达式最大长度限制（防超大输入 DoS）。
pub const MAX_EXPR_LEN: usize = 2048;
/// 表达式 AST 最大嵌套深度（防深层括号触发栈溢出）。
pub const MAX_EXPR_DEPTH: usize = 32;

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
    pub(crate) fn allows_client_ip(self) -> bool {
        !matches!(self, Self::RouteMatch)
    }

    #[inline]
    pub(crate) fn allows_response(self) -> bool {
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
