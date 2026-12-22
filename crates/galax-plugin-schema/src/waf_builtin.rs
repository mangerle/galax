//! WAF 内置规则目录：纯 Rust 自研的 OWASP CRS 高置信度子集。
//!
//! # 设计原理（Why）
//! - 规则编号与部分检测思路参考 OWASP CRS v4.31.0（Apache-2.0），但全部由本仓库
//!   以纯 Rust 方式独立实现，不解析 `SecRule`，不加载 CRS `.conf` 文件，也不宣称与
//!   完整 CRS 等价；
//! - 每条规则拥有独立 ID、分组、来源约束与分值，使日志、异常评分与字段级例外白名单
//!   可以精确到单条规则，而不是只能关闭整个攻击类别；
//! - 只默认启用高置信度规则，避免为了追求数量引入大范围泛化模式造成业务误伤。

use crate::waf::{WafRule, WafSeverity, WafTarget};

const TARGET_ALL: &[WafTarget] = &[
    WafTarget::Path,
    WafTarget::Query,
    WafTarget::Header,
    WafTarget::Cookie,
    WafTarget::Body,
];
const TARGET_HEADER: &[WafTarget] = &[WafTarget::Header];
const TARGET_PATH: &[WafTarget] = &[WafTarget::Path];
const TARGET_PATH_QUERY_HEADER_COOKIE: &[WafTarget] = &[
    WafTarget::Path,
    WafTarget::Query,
    WafTarget::Header,
    WafTarget::Cookie,
];
const TARGET_QUERY_HEADER_COOKIE_BODY: &[WafTarget] = &[
    WafTarget::Query,
    WafTarget::Header,
    WafTarget::Cookie,
    WafTarget::Body,
];

const TAGS_SQLI: &[&str] = &["owasp-crs", "v4.31", "attack-sqli"];
const TAGS_XSS: &[&str] = &["owasp-crs", "v4.31", "attack-xss"];
const TAGS_LFI: &[&str] = &["owasp-crs", "v4.31", "attack-lfi"];
const TAGS_RCE: &[&str] = &["owasp-crs", "v4.31", "attack-rce"];
const TAGS_PROTOCOL: &[&str] = &["owasp-crs", "v4.31", "attack-protocol"];
const TAGS_SCANNER: &[&str] = &["owasp-crs", "v4.31", "attack-scanner"];
const TAGS_PHP: &[&str] = &["owasp-crs", "v4.31", "attack-injection-php"];
const TAGS_GENERIC: &[&str] = &["owasp-crs", "v4.31", "attack-generic"];
const TAGS_JAVA: &[&str] = &["owasp-crs", "v4.31", "attack-java"];

/// 内置规则匹配器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WafBuiltinMatcher {
    /// 纯 Rust SQL 注入词法状态机。
    SqlLexer,
    /// 纯 Rust XSS 标签/属性/协议词法分析器。
    XssLexer,
    /// 字节正则（Unicode 关闭，编译期校验）。
    Regex(&'static str),
    /// 请求级结构检查（请求方法、Header 组合等）。
    Structural(WafStructuralCheck),
}

/// 请求级协议结构检查类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WafStructuralCheck {
    /// GET/HEAD 携带非零 Content-Length。
    GetHeadWithBody,
    /// GET/HEAD 携带 Transfer-Encoding。
    GetHeadWithTransferEncoding,
    /// 存在多个 Content-Type 请求头。
    MultipleContentType,
}

/// 单条内置检测规则定义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WafBuiltinRule {
    /// 稳定规则 ID（用于日志、评分、例外白名单与自定义规则冲突校验）。
    pub id: &'static str,
    /// 所属规则分组（对应 `rules` 配置项）。
    pub group: WafRule,
    /// 命中后累计的风险分。
    pub score: u32,
    /// 严重级别。
    pub severity: WafSeverity,
    /// 允许生效的输入来源。
    pub targets: &'static [WafTarget],
    /// 可选的字段名约束；Header 名称大小写不敏感，其余来源精确匹配。
    pub field_name: Option<&'static str>,
    /// 匹配器实现方式。
    pub matcher: WafBuiltinMatcher,
    /// 命中说明（仅用于日志，不直接返回给客户端）。
    pub message: &'static str,
    /// 规则标签。
    pub tags: &'static [&'static str],
}

/// 全部内置规则目录（由 [waf](crate::waf) 的配置校验与数据面共同消费）。
pub const WAF_BUILTIN_RULES: &[WafBuiltinRule] = &[
    WafBuiltinRule {
        id: "942100",
        group: WafRule::SqlInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::SqlLexer,
        message: "SQL 注入攻击（词法特征）",
        tags: TAGS_SQLI,
    },
    WafBuiltinRule {
        id: "942140",
        group: WafRule::SqlInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:information_schema|performance_schema|sys\.sysdatabases|mysql\.(?:user|db|mysql)|pg_catalog\.pg_(?:shadow|authid|class)|sqlite_master)\b",
        ),
        message: "SQL 注入：探测数据库系统表或库名",
        tags: TAGS_SQLI,
    },
    WafBuiltinRule {
        id: "942151",
        group: WafRule::SqlInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:extractvalue|updatexml|gtid_subset|gtid_subtract|json_error|pg_sleep|utl_inaddr|ora_hash|dbms_pipe)\s*\(",
        ),
        message: "SQL 注入：高危数据库函数调用",
        tags: TAGS_SQLI,
    },
    WafBuiltinRule {
        id: "942160",
        group: WafRule::SqlInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)\b(?:sleep|benchmark|pg_sleep)\s*\("),
        message: "SQL 注入：时间盲注函数调用",
        tags: TAGS_SQLI,
    },
    WafBuiltinRule {
        id: "942500",
        group: WafRule::SqlInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)/\*![0-9]{0,5}"),
        message: "SQL 注入：MySQL 可执行注释",
        tags: TAGS_SQLI,
    },
    WafBuiltinRule {
        id: "941100",
        group: WafRule::Xss,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::XssLexer,
        message: "跨站脚本攻击（XSS 词法特征）",
        tags: TAGS_XSS,
    },
    WafBuiltinRule {
        id: "941180",
        group: WafRule::Xss,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:\bdocument\.(?:cookie|domain|write)\b|\bwindow\.location\s*=|\binnerHTML\s*=|\bappendChild\s*\(|\beval\s*\(\s*(?:atob|unescape|decodeURIComponent))",
        ),
        message: "XSS：敏感浏览器对象或 DOM 操作",
        tags: TAGS_XSS,
    },
    WafBuiltinRule {
        id: "941390",
        group: WafRule::Xss,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:eval|new\s+Function|set(?:Timeout|Interval)|alert|prompt|confirm)\s*\(",
        ),
        message: "XSS：可疑 JavaScript 函数调用",
        tags: TAGS_XSS,
    },
    WafBuiltinRule {
        id: "930110",
        group: WafRule::PathTraversal,
        score: 10,
        severity: WafSeverity::Medium,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:^|[/\\;])\.{2,3}[/\\;]|\.\.(?:%2f|%5c)|%2e%2e(?:%2f|%5c|/|\\)|\.%2e(?:%2f|%5c|/|\\)|%2e\.(?:%2f|%5c|/|\\)",
        ),
        message: "路径穿越攻击",
        tags: TAGS_LFI,
    },
    WafBuiltinRule {
        id: "930120",
        group: WafRule::PathTraversal,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:^|[/\\])(?:etc[/\\](?:passwd|shadow|group|hosts|sudoers)|proc[/\\]self[/\\](?:environ|cmdline|maps|fd)|sys[/\\]class[/\\]|windows[/\\](?:win\.ini|system32)|boot\.ini|win\.ini)\b",
        ),
        message: "操作系统敏感文件访问尝试",
        tags: TAGS_LFI,
    },
    WafBuiltinRule {
        id: "930130",
        group: WafRule::PathTraversal,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_PATH,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:^|/)\.(?:git|svn|hg)(?:/|$)|(?:^|/)(?:\.htaccess|\.htpasswd|\.DS_Store|\.bash_history|web\.xml)(?:$|/)|(?:^|/)\.env(?:$|[/.])|(?:^|/)(?:composer\.(?:json|lock)|package-lock\.json)(?:$|/)",
        ),
        message: "受限敏感文件访问尝试",
        tags: TAGS_LFI,
    },
    WafBuiltinRule {
        id: "932130",
        group: WafRule::CommandInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)`[^`\r\n]{1,256}`|\$\([^)\r\n]{1,256}\)"),
        message: "命令注入：Shell 表达式执行",
        tags: TAGS_RCE,
    },
    WafBuiltinRule {
        id: "932250",
        group: WafRule::CommandInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)[;|&]\s*(?:sudo\s+)?(?:cat|ls|whoami|id|nc|netcat|ncat|curl|wget|bash|sh|zsh|dash|cmd(?:\.exe)?|powershell(?:\.exe)?|python[23]?|perl|php|ruby|node|nslookup|ping|telnet|socat|chmod|chown|rm|mv|cp|touch|find|awk|sed|grep|env|export|echo|base64|openssl|wscript|cscript|certutil|bitsadmin|mshta|regsvr32|rundll32)\b",
        ),
        message: "命令注入：Unix/Windows 命令执行",
        tags: TAGS_RCE,
    },
    WafBuiltinRule {
        id: "932120",
        group: WafRule::CommandInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:powershell(?:\.exe)?|pwsh(?:\.exe)?)\b|\bAdd-(?:Computer|Content|History|Member|Type)\b|\bPSSnapin\b|\bInvoke-Expression\b|\bIEX\s*\(|\bcmd(?:\.exe)?\s+/c\b",
        ),
        message: "命令注入：PowerShell/Windows 命令特征",
        tags: TAGS_RCE,
    },
    WafBuiltinRule {
        id: "932160",
        group: WafRule::CommandInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"\(\s*\)\s*\{\s*:\s*;\s*\}\s*;"),
        message: "命令注入：Shellshock 特征",
        tags: TAGS_RCE,
    },
    WafBuiltinRule {
        id: "921110",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:\r\n|\r|\n)\s*(?:(?:GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS|TRACE|CONNECT)\s+[^\r\n]+\s+HTTP/[0-9]|HTTP/[0-9]|Host\s*:)",
        ),
        message: "协议攻击：请求行/请求走私注入",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "921120",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_QUERY_HEADER_COOKIE_BODY,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:\r\n|\r|\n)[^\r\n]{0,256}?(?:content-(?:type|length)|set-cookie|location)\s*:",
        ),
        message: "协议攻击：响应头注入/响应拆分",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "921140",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_HEADER,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"[\r\n]"),
        message: "协议攻击：请求头包含换行控制字符",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "921190",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_PATH,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"[\r\n]"),
        message: "协议攻击：请求路径包含换行控制字符",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "920270",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_PATH_QUERY_HEADER_COOKIE,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"\x00"),
        message: "协议违规：请求包含空字节",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "920170",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_HEADER,
        field_name: Some("content-length"),
        matcher: WafBuiltinMatcher::Structural(WafStructuralCheck::GetHeadWithBody),
        message: "协议违规：GET/HEAD 请求携带非空请求体",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "920171",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_HEADER,
        field_name: Some("transfer-encoding"),
        matcher: WafBuiltinMatcher::Structural(WafStructuralCheck::GetHeadWithTransferEncoding),
        message: "协议违规：GET/HEAD 请求携带 Transfer-Encoding",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "920620",
        group: WafRule::ProtocolViolation,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_HEADER,
        field_name: Some("content-type"),
        matcher: WafBuiltinMatcher::Structural(WafStructuralCheck::MultipleContentType),
        message: "协议违规：存在多个 Content-Type 请求头",
        tags: TAGS_PROTOCOL,
    },
    WafBuiltinRule {
        id: "913100",
        group: WafRule::ScannerDetection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_HEADER,
        field_name: Some("user-agent"),
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:sqlmap|nikto|nuclei|masscan|zgrab2?|wpscan|dirbuster|gobuster|ffuf|feroxbuster|whatweb|arachni|skipfish|openvas|nessus|acunetix|appscan|w3af|joomscan|droopescan|commix|dalfox|xsser|wfuzz|dirb|hydra|medusa|nmap)\b",
        ),
        message: "扫描器识别：User-Agent 命中常见安全扫描工具",
        tags: TAGS_SCANNER,
    },
    WafBuiltinRule {
        id: "933100",
        group: WafRule::PhpInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)<\?(?:php(?:\s|=|$)|=)|\[/?php\]|\{/?php\}"),
        message: "PHP 注入：PHP 开放标签",
        tags: TAGS_PHP,
    },
    WafBuiltinRule {
        id: "933140",
        group: WafRule::PhpInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)php://(?:std(?:in|out|err)|input|output|filter|memory|temp)",
        ),
        message: "PHP 注入：php:// 协议流访问",
        tags: TAGS_PHP,
    },
    WafBuiltinRule {
        id: "933160",
        group: WafRule::PhpInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\b(?:eval|assert|system|exec|shell_exec|passthru|popen|proc_open|pcntl_exec|base64_decode|gzinflate|str_rot13|create_function|call_user_func(?:_array)?|unserialize|file_put_contents|move_uploaded_file)\s*\(",
        ),
        message: "PHP 注入：高危 PHP 函数调用",
        tags: TAGS_PHP,
    },
    WafBuiltinRule {
        id: "933200",
        group: WafRule::PhpInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)\b(?:expect|phar|glob|rar|zip|bzip2|ogg|ssh2)://"),
        message: "PHP 注入：危险 PHP 包装器协议",
        tags: TAGS_PHP,
    },
    WafBuiltinRule {
        id: "934100",
        group: WafRule::GenericInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r#"(?i)\brequire\s*\(\s*['"]child_process['"]\s*\)|\bprocess\s*\.\s*(?:mainModule|binding|dlopen)\b|\bmodule\s*\.\s*exports\s*=|\bglobal\s*\.\s*process\b|\bnew\s+Function\s*\("#,
        ),
        message: "通用注入：Node.js 敏感对象或函数访问",
        tags: TAGS_GENERIC,
    },
    WafBuiltinRule {
        id: "934110",
        group: WafRule::GenericInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)(?:169\.254\.169\.254|metadata\.google\.internal|100\.100\.100\.200|169\.254\.170\.2|metadata\.azure\.com|fd00:ec2::254)",
        ),
        message: "通用注入：云元数据地址 SSRF 尝试",
        tags: TAGS_GENERIC,
    },
    WafBuiltinRule {
        id: "934130",
        group: WafRule::GenericInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r#"(?i)__proto__|\bconstructor\s*(?:\.|\[\s*['"]?)\s*prototype\b"#,
        ),
        message: "通用注入：JavaScript 原型污染",
        tags: TAGS_GENERIC,
    },
    WafBuiltinRule {
        id: "934180",
        group: WafRule::GenericInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\{\{[^}\r\n]{0,128}(?:__class__|__mro__|__subclasses__|config\.|request\.|self\.|application\.)|\$\{[^}\r\n]{0,128}(?:Runtime\.getRuntime|ProcessBuilder|T\s*\()|#\{\s*T\s*\(",
        ),
        message: "通用注入：服务端模板注入特征",
        tags: TAGS_GENERIC,
    },
    WafBuiltinRule {
        id: "944150",
        group: WafRule::JavaInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(
            r"(?i)\$\{\s*jndi\s*:\s*(?:ldap|rmi|dns|iiop|http|https|nis|nds|corba)\b|\$\{\s*\$\{[^}]{1,32}\}\s*ndi\s*:",
        ),
        message: "Java 注入：JNDI/Log4Shell 载荷",
        tags: TAGS_JAVA,
    },
    WafBuiltinRule {
        id: "944100",
        group: WafRule::JavaInjection,
        score: 10,
        severity: WafSeverity::High,
        targets: TARGET_ALL,
        field_name: None,
        matcher: WafBuiltinMatcher::Regex(r"(?i)\bjava\.lang\.(?:runtime|processbuilder)\b"),
        message: "Java 注入：敏感 Java 运行时类访问",
        tags: TAGS_JAVA,
    },
];

/// 返回全部内置规则分组与具体规则 ID 组成的已知标识集合。
pub fn builtin_known_rule_ids() -> std::collections::HashSet<&'static str> {
    let mut ids = std::collections::HashSet::with_capacity(WAF_BUILTIN_RULES.len() + 16);
    for rule in crate::waf::default_all_rules() {
        ids.insert(rule.rule_id());
    }
    for rule in WAF_BUILTIN_RULES {
        ids.insert(rule.id);
    }
    ids
}

/// 返回指定规则分组下的全部内置规则定义。
pub fn builtin_rules_for_group(group: WafRule) -> impl Iterator<Item = &'static WafBuiltinRule> {
    WAF_BUILTIN_RULES
        .iter()
        .filter(move |rule| rule.group == group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::waf::default_all_rules;

    #[test]
    fn catalog_ids_are_unique_and_do_not_collide_with_groups() {
        let mut ids = builtin_known_rule_ids();
        assert!(ids.remove("SqlInjection"));
        let mut seen = std::collections::HashSet::with_capacity(WAF_BUILTIN_RULES.len());
        for rule in WAF_BUILTIN_RULES {
            assert!(
                ids.contains(rule.id),
                "规则 ID [{}] 未进入已知集合",
                rule.id
            );
            assert!(seen.insert(rule.id), "内置规则 ID [{}] 重复", rule.id);
            assert!(
                default_all_rules().contains(&rule.group),
                "规则 [{}] 所属分组未在默认列表中",
                rule.id
            );
        }
    }

    #[test]
    fn all_builtin_rule_groups_have_at_least_one_rule() {
        for group in default_all_rules() {
            assert!(
                builtin_rules_for_group(group).next().is_some(),
                "内置规则分组 [{:?}] 缺少具体规则",
                group
            );
        }
    }
}
