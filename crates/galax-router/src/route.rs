use galax_model::{
    PluginDefinition, Predicates, RetryConfig, RouteDefinition, StaticMountMode, TimeoutConfig,
    UpstreamTarget,
};
use http::header::{HOST, HeaderName};

use crate::registry::HeaderLookup;
use std::borrow::Cow;
use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::sync::Arc;

/// 编译期预计算的方法位掩码（覆盖标准 HTTP 方法，热路径单次按位与判定）。
#[derive(Debug, Clone)]
pub(crate) struct MethodMask {
    /// `u16` 比特位覆盖 GET/POST/PUT/DELETE/PATCH/HEAD/OPTIONS/CONNECT/TRACE，
    /// 最高位 `1 << 15` 置 1 表示未配置方法限制（匹配任意方法）。
    bits: u16,
    /// 罕见的非标准扩展方法（如 WebDAV `PROPFIND`），仅当配置包含非常规方法时非空。
    extra: Vec<String>,
}

impl MethodMask {
    const MATCH_ALL_BIT: u16 = 1 << 15;

    /// 将标准 HTTP 方法快速映射为位掩码单比特（按长度与首字节一次分派，避免串行扫描）。
    #[inline]
    pub(crate) fn method_bit(method: &str) -> Option<u16> {
        let bytes = method.as_bytes();
        let first = bytes.first()?.to_ascii_uppercase();
        match (bytes.len(), first) {
            (3, b'G') if method.eq_ignore_ascii_case("GET") => Some(1 << 0),
            (3, b'P') if method.eq_ignore_ascii_case("PUT") => Some(1 << 2),
            (4, b'P') if method.eq_ignore_ascii_case("POST") => Some(1 << 1),
            (4, b'H') if method.eq_ignore_ascii_case("HEAD") => Some(1 << 5),
            (5, b'P') if method.eq_ignore_ascii_case("PATCH") => Some(1 << 4),
            (5, b'T') if method.eq_ignore_ascii_case("TRACE") => Some(1 << 8),
            (6, b'D') if method.eq_ignore_ascii_case("DELETE") => Some(1 << 3),
            (7, b'O') if method.eq_ignore_ascii_case("OPTIONS") => Some(1 << 6),
            (7, b'C') if method.eq_ignore_ascii_case("CONNECT") => Some(1 << 7),
            _ => None,
        }
    }

    fn compile(methods: Option<&[String]>) -> Self {
        let Some(list) = methods else {
            return Self {
                bits: Self::MATCH_ALL_BIT,
                extra: Vec::new(),
            };
        };
        let mut bits = 0u16;
        let mut extra = Vec::new();
        for m in list {
            if let Some(bit) = Self::method_bit(m) {
                bits |= bit;
            } else {
                extra.push(m.clone());
            }
        }
        Self { bits, extra }
    }

    /// 使用路由匹配入口一次性预解析的 `method_bit` 执行 O(1) 位掩码判定。
    #[inline]
    fn matches_preparsed(&self, method_bit: Option<u16>, method: &str) -> bool {
        if (self.bits & Self::MATCH_ALL_BIT) != 0 {
            return true;
        }
        if let Some(bit) = method_bit
            && (self.bits & bit) != 0
        {
            return true;
        }
        self.extra.iter().any(|m| m.eq_ignore_ascii_case(method))
    }
}

/// 编译期预规范化的 Host 匹配模式，避免每次请求重复执行 IPv6 解析与去尾点分配。
#[derive(Debug, Clone)]
pub(crate) enum CompiledHostPattern {
    /// 全局通配 `*`
    Any,
    /// 精确匹配（已去除方括号、尾点并完成 IPv6 规范化）
    Exact(String),
    /// 单段前缀通配符（如 `*.example.com`）
    WildcardSuffix(String),
}

impl CompiledHostPattern {
    fn compile(raw: &str) -> Self {
        let normalized = normalize_host_literal(raw);
        let p = normalized.as_ref();
        if p == "*" {
            Self::Any
        } else if p.starts_with("*.") {
            Self::WildcardSuffix(p.to_ascii_lowercase())
        } else {
            Self::Exact(p.to_ascii_lowercase())
        }
    }

    #[inline]
    fn matches_normalized(&self, normalized_host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(pat) => pat.eq_ignore_ascii_case(normalized_host),
            Self::WildcardSuffix(pat) => galax_model::matches_wildcard_suffix(pat, normalized_host),
        }
    }
}

/// 编译期上游 URI 驻留池：消除十万/百万级路由共享相同上游 URI 的重复堆分配。
///
/// 当前仅驻留 `Route.uri`；路径模式等其余字符串仍各自持有 `Arc<str>`，
/// 增量构建路径也不经过本驻留池。
#[derive(Default)]
pub(crate) struct StringInterner {
    pool: HashSet<Arc<str>>,
}

impl StringInterner {
    #[inline]
    pub(crate) fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(existing) = self.pool.get(value) {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(value);
        self.pool.insert(Arc::clone(&arc));
        arc
    }
}

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: Arc<str>,
    pub uri: Arc<str>,
    pub order: i32,
    pub predicates: Predicates,
    pub plugins: Vec<PluginDefinition>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
    pub static_mount: Option<StaticMountMode>,
    pub timeout: Option<TimeoutConfig>,
    pub retry: Option<RetryConfig>,
    pub target: UpstreamTarget,
    /// 预编译的 Method 位掩码
    method_mask: MethodMask,
    /// 预规范化的 Host 模式列表（为空表示未配置 Host 限制）
    compiled_hosts: Vec<CompiledHostPattern>,
    /// 编译期解析完成的 Header 断言列表，避免每请求按字符串重复解析 HeaderName。
    compiled_headers: Vec<(HeaderName, galax_model::predicates::HeaderMatch)>,
    /// Header 断言中存在非法名称时置位，保证该路由永不匹配（与原按字符串查询失败语义一致）。
    has_invalid_header_predicate: bool,
    /// 编译期预解析的 `predicates.expr` 引用请求头表，消除热路径 `HeaderName::from_bytes`。
    compiled_expr_headers: Vec<(Box<str>, HeaderName)>,
}

/// 从路由配置一次性预计算出的编译期派生字段。
struct CompiledRouteFields {
    target: UpstreamTarget,
    method_mask: MethodMask,
    compiled_hosts: Vec<CompiledHostPattern>,
    compiled_headers: Vec<(HeaderName, galax_model::predicates::HeaderMatch)>,
    has_invalid_header_predicate: bool,
    compiled_expr_headers: Vec<(Box<str>, HeaderName)>,
}

impl CompiledRouteFields {
    fn compile(uri: &str, predicates: &Predicates) -> Self {
        let target = UpstreamTarget::parse(uri);
        let method_mask = MethodMask::compile(predicates.method.as_deref());
        let compiled_hosts = predicates
            .host
            .as_deref()
            .map(|hosts| {
                hosts
                    .iter()
                    .map(|h| CompiledHostPattern::compile(h))
                    .collect()
            })
            .unwrap_or_default();
        let mut compiled_headers = Vec::new();
        let mut has_invalid_header_predicate = false;
        if let Some(headers) = predicates.header.as_ref() {
            compiled_headers.reserve(headers.len());
            for (name, matcher) in headers {
                match HeaderName::from_bytes(name.as_bytes()) {
                    Ok(header_name) => compiled_headers.push((header_name, matcher.clone())),
                    Err(_) => has_invalid_header_predicate = true,
                }
            }
        }
        let mut compiled_expr_headers = Vec::new();
        if let Some(expr) = predicates.expr.as_ref() {
            let names = expr.referenced_request_headers();
            compiled_expr_headers.reserve(names.len());
            for lower_name in names {
                if let Ok(header_name) = HeaderName::from_bytes(lower_name.as_bytes()) {
                    compiled_expr_headers.push((Box::<str>::from(lower_name), header_name));
                }
            }
        }
        Self {
            target,
            method_mask,
            compiled_hosts,
            compiled_headers,
            has_invalid_header_predicate,
            compiled_expr_headers,
        }
    }
}

/// 构造运行时路由所需的原始字段，隔离池化/拥有型两种来源的差异。
struct RouteFields {
    id: Arc<str>,
    uri: Arc<str>,
    order: i32,
    predicates: Predicates,
    plugins: Vec<PluginDefinition>,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
    static_mount: Option<StaticMountMode>,
    timeout: Option<TimeoutConfig>,
    retry: Option<RetryConfig>,
}

impl Route {
    fn from_fields(fields: RouteFields) -> Self {
        let compiled = CompiledRouteFields::compile(&fields.uri, &fields.predicates);
        let RouteFields {
            id,
            uri,
            order,
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            static_mount,
            timeout,
            retry,
        } = fields;
        Route {
            id,
            uri,
            order,
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            static_mount,
            timeout,
            retry,
            target: compiled.target,
            method_mask: compiled.method_mask,
            compiled_hosts: compiled.compiled_hosts,
            compiled_headers: compiled.compiled_headers,
            has_invalid_header_predicate: compiled.has_invalid_header_predicate,
            compiled_expr_headers: compiled.compiled_expr_headers,
        }
    }

    /// 查找 `predicates.expr` 编译期预解析的请求头名（热路径零 `HeaderName::from_bytes` 解析）。
    #[inline]
    pub(crate) fn expr_header_name(&self, lower_name: &str) -> Option<&HeaderName> {
        self.compiled_expr_headers
            .iter()
            .find(|(k, _)| k.as_ref() == lower_name)
            .map(|(_, name)| name)
    }

    /// 基于只读配置引用的池化构建，避免先全量克隆 `RouteDefinition` 数组再转换。
    pub(crate) fn from_def_interned(def: &RouteDefinition, pool: &mut StringInterner) -> Self {
        Self::from_fields(RouteFields {
            id: Arc::from(def.id.as_str()),
            uri: pool.intern(&def.uri),
            order: def.order,
            predicates: def.predicates.clone(),
            plugins: def.plugins.clone(),
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
            static_mount: def.static_mount,
            timeout: def.timeout.clone(),
            retry: def.retry.clone(),
        })
    }
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        let RouteDefinition {
            id,
            uri,
            order,
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            static_mount,
            timeout,
            retry,
        } = def;
        Self::from_fields(RouteFields {
            id: Arc::from(id),
            uri: Arc::from(uri),
            order,
            predicates,
            plugins,
            strip_prefix,
            strip_index,
            static_mount,
            timeout,
            retry,
        })
    }
}

impl Route {
    /// 获取编译期预规范化的 Host 模式切片，供路由表按 Host 分桶构建索引。
    #[inline]
    pub(crate) fn compiled_hosts(&self) -> &[CompiledHostPattern] {
        &self.compiled_hosts
    }

    /// 零克隆借用版断言谓词评估：支持 `skip_host_check` 跳过已由 Host 分桶保证的冗余 Host 校验。
    ///
    /// `skip_host_check` 依赖路由注册中心“已命中 Host 专属桶即代表 Host 断言成立”的内部不变式，
    /// 仅允许注册中心内部匹配器调用，禁止外泄为公共接口以免绕过 Host 安全边界。
    pub(crate) fn matches_predicates_borrowed_ext<H, FQ>(
        &self,
        method_bit: Option<u16>,
        method: &str,
        headers: &H,
        mut match_query_param: FQ,
        skip_host_check: bool,
    ) -> bool
    where
        H: HeaderLookup + ?Sized,
        FQ: FnMut(&str, &mut dyn FnMut(&str) -> bool) -> bool,
    {
        // 1. Method 断言校验 (使用入口预解析的位掩码执行 O(1) 判定)
        if !self.method_mask.matches_preparsed(method_bit, method) {
            return false;
        }
        if self.has_invalid_header_predicate {
            return false;
        }

        // 2. Header 断言校验 (多键值对 AND，单键多值 OR；使用编译期已解析 HeaderName)
        for (name, matcher) in &self.compiled_headers {
            let mut matched = false;
            headers.for_each_header(name, &mut |val| {
                if matcher.matches(val) {
                    matched = true;
                    return false;
                }
                true
            });
            if !matched {
                return false;
            }
        }

        // 3. Host 断言校验 (多条 OR，已由 Host 专属桶命中的路由可跳过冗余校验)
        if !skip_host_check && !self.compiled_hosts.is_empty() {
            let mut matched = false;
            headers.for_each_header(&HOST, &mut |raw_host| {
                let normalized = normalize_host(raw_host);
                if self
                    .compiled_hosts
                    .iter()
                    .any(|pat| pat.matches_normalized(normalized.as_ref()))
                {
                    matched = true;
                    return false;
                }
                true
            });

            if !matched {
                return false;
            }
        }

        // 4. Query 断言校验 (多键值对 AND，零克隆借用比对)
        if let Some(queries) = &self.predicates.query {
            for (name, matcher) in queries {
                let mut hit = false;
                if !match_query_param(name, &mut |val| {
                    let ok = matcher.matches(val);
                    if ok {
                        hit = true;
                    }
                    ok
                }) || !hit
                {
                    return false;
                }
            }
        }

        true
    }
}

/// 将请求侧原始 Host Header 规范化为统一比较形式（剥离端口、去尾点、去方括号并规范化 IPv6）。
pub(crate) fn normalize_host(raw_host: &str) -> Cow<'_, str> {
    normalize_host_literal(clean_host_port(raw_host))
}

/// 对不含端口的 Host 字面量执行统一规范化（去 IPv6 方括号、去尾点并规范化 IPv6 文本）。
fn normalize_host_literal(host: &str) -> Cow<'_, str> {
    let host = strip_ipv6_brackets(host);
    let host = trim_trailing_dot(host);
    canonicalize_ipv6(host)
}

/// 清洗 Host 头部，剥离可能存在的端口号，支持 IPv4、IPv6 及标准域名。
fn clean_host_port(host: &str) -> &str {
    let trimmed = host.trim();
    if trimmed.starts_with('[') {
        // IPv6 地址如 "[::1]:8080" 或 "[2001:db8::1]"
        if let Some(end_bracket) = trimmed.rfind(']') {
            return &trimmed[..=end_bracket];
        }
    }
    // 未括 IPv6 字面量(如 "2001:db8::1"):不含 ':' 的普通域名/IPv4 直接跳过 IPv6 解析。
    if trimmed.contains(':') && trimmed.parse::<Ipv6Addr>().is_ok() {
        return trimmed;
    }
    // 域名或 IPv4 如 "api.example.com:8080" 或 "127.0.0.1:8080"
    match trimmed.split_once(':') {
        Some((domain, _port)) => domain,
        None => trimmed,
    }
}

/// 剥离 IPv6 地址的方括号(如有)。Host 头的 authority 形式恒带方括号
/// (`[::1]:8080`),配置则可能写成 `::1` 或 `[::1]`——两侧统一剥离后比较,
/// 两种写法等价。
///
/// 仅当括号内是**合法 IPv6 地址**时才剥离:非 IPv6 的方括号输入(如配置笔误
/// `[example.com]`)保持原样,避免把「原本永不匹配」的无效配置静默变为
/// 「匹配 example.com」的语义变化(纯增匹配原则:只放宽 `::1` ↔ `[::1]`
/// 两种 IPv6 写法,不改变任何既有匹配行为)。
fn strip_ipv6_brackets(s: &str) -> &str {
    if let Some(inner) = s.strip_prefix('[')
        && let Some(inner) = inner.strip_suffix(']')
        && inner.parse::<Ipv6Addr>().is_ok()
    {
        return inner;
    }
    s
}

/// 剥离 DNS FQDN 结尾点(若存在且剥离后非空),用于匹配前的归一化比较。
/// 裸 `.` 或空串保持原样,避免把无效输入变成匹配空主机。
fn trim_trailing_dot(s: &str) -> &str {
    match s.strip_suffix('.') {
        Some(stripped) if !stripped.is_empty() => stripped,
        _ => s,
    }
}

/// IPv6 文本规范化:可解析为 IPv6 地址时返回规范化后的字符串形式
/// (`::1` 与 `0:0:0:0:0:0:0:1` 是同一地址、文本不同,归一为同一形式后比较),
/// 否则原样借用返回。仅当两侧都可解析为 IPv6 时才可能触发规范化比较,
/// 对非 IPv6 输入零行为变化(纯增匹配)。
fn canonicalize_ipv6(s: &str) -> Cow<'_, str> {
    if !s.contains(':') {
        return Cow::Borrowed(s);
    }
    match s.parse::<Ipv6Addr>() {
        Ok(addr) => Cow::Owned(addr.to_string()),
        Err(_) => Cow::Borrowed(s),
    }
}

/// 匹配域名，支持全局通配 `*`、精确匹配与 `*.example.com` 前缀通配符匹配（仅测试辅助复用）。
#[cfg(test)]
fn match_host(pattern: &str, host: &str) -> bool {
    let compiled = CompiledHostPattern::compile(pattern);
    let normalized = normalize_host(host);
    compiled.matches_normalized(normalized.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_host_port() {
        assert_eq!(clean_host_port("api.example.com:8080"), "api.example.com");
        assert_eq!(clean_host_port("api.example.com"), "api.example.com");
        assert_eq!(clean_host_port("[::1]:8080"), "[::1]");
        assert_eq!(clean_host_port("[2001:db8::1]"), "[2001:db8::1]");
    }

    /// 回归:未括 IPv6 字面量不得被冒号切分截断成首段
    /// (旧实现把 "2001:db8::1:8080" 切成 "2001",与 host 谓词静默失配)。
    #[test]
    fn test_clean_host_port_unbracketed_ipv6() {
        assert_eq!(clean_host_port("2001:db8::1"), "2001:db8::1");
        assert_eq!(clean_host_port("2001:db8::1:8080"), "2001:db8::1:8080");
        // 域名/带端口域名不受影响
        assert_eq!(clean_host_port("api.example.com:8080"), "api.example.com");
        assert_eq!(clean_host_port("127.0.0.1:8080"), "127.0.0.1");
    }

    #[test]
    fn test_match_host_wildcards() {
        assert!(match_host("*", "api.example.com"));
        assert!(match_host("*", "anything"));
        assert!(match_host("api.example.com", "API.EXAMPLE.COM"));
        assert!(match_host("*.example.com", "sub.example.com"));
        assert!(!match_host("*.example.com", "notexample.com"));
        assert!(!match_host("*.example.com", "example.com"));
        // 单 label 语义:*.example.com 不匹配多级子域
        assert!(!match_host("*.example.com", "a.b.example.com"));
        assert!(match_host("*.sub.example.com", "api.sub.example.com"));
    }

    /// 回归:IPv6 host 谓词两种写法(带/不带方括号)必须等价。
    /// clean_host_port 返回带括号的 authority 形式(`[::1]`),配置写 `::1` 时
    /// 旧实现两侧字符串不等、恒不匹配,IPv6 服务 host 谓词静默失效。
    #[test]
    fn test_match_host_ipv6_bracket_normalization() {
        // 配置带括号、实际带括号(clean_host_port 产出形态)
        assert!(match_host("[::1]", "[::1]"));
        // 配置不带括号、实际带括号(旧实现不匹配)
        assert!(match_host("::1", "[::1]"));
        // 配置带括号、实际不带括号
        assert!(match_host("[::1]", "::1"));
        // 两端都不带括号
        assert!(match_host("::1", "::1"));
        // IPv6 带端口经 clean_host_port 剥端口后仍为 [::1],命中
        assert!(match_host("::1", clean_host_port("[::1]:8080")));
        // 大小写不敏感仍生效
        assert!(match_host("[2001:DB8::1]", "[2001:db8::1]"));
        // 方括号不作为普通域名的字面量:非括号形态的 [] 不得被误剥
        assert!(!match_host("[example.com]", "example.com"));
        assert!(match_host("example.com", "example.com"));
    }
}
