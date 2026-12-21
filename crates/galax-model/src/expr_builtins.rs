//! 规则表达式引擎内建函数实现（编译期预解析 + 热路径零副作用求值）。
//!
//! # 设计原理（Why）
//! - 将 `regex_match`、`cidr_match`、`time_in_range` 的解析与校验前移至配置编译期，
//!   避免热路径重复编译正则、解析 CIDR 或加载时区，并将非法配置拦截在发布阶段；
//! - 将 `hmac_sha256`、`base64_decode`、`jwt_claim` 收敛为无副作用纯函数，配合输入长度上限保护，
//!   防范畸形超大请求头引发的内存放大与 CPU 消耗。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use sha2::Sha256;

use crate::predicates::REGEX_SIZE_LIMIT;

/// `base64_decode` 与 `jwt_claim` 单个输入片段的最大字节数限制（防超大请求头 DoS）。
const MAX_DECODE_INPUT_BYTES: usize = 64 * 1024;
/// 正则表达式模式文本最大长度限制。
const MAX_REGEX_PATTERN_LEN: usize = 512;

type HmacSha256 = Hmac<Sha256>;

/// 编译期预编译的正则匹配器（按原始模式串比较相等性，支持克隆共享）。
#[derive(Debug, Clone)]
pub struct CompiledExprRegex {
    pattern: String,
    regex: Arc<Regex>,
}

impl PartialEq for CompiledExprRegex {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Eq for CompiledExprRegex {}

impl CompiledExprRegex {
    /// 编译正则表达式字符串；超长或语法非法时返回中文错误。
    ///
    /// # Errors
    /// 模式为空、超过长度上限或正则编译失败时返回错误。
    pub fn compile(pattern: &str) -> Result<Self, String> {
        if pattern.is_empty() {
            return Err("regex_match 正则表达式不能为空".to_string());
        }
        if pattern.len() > MAX_REGEX_PATTERN_LEN {
            return Err(format!(
                "regex_match 正则表达式长度超过上限 ({} > {})",
                pattern.len(),
                MAX_REGEX_PATTERN_LEN
            ));
        }
        // 与 RegexSpec 统一使用 RegexBuilder 施加 NFA/DFA 状态机内存上限，防恶意模式编译 OOM。
        let regex = RegexBuilder::new(pattern)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(2 * REGEX_SIZE_LIMIT)
            .build()
            .map_err(|err| format!("regex_match 正则表达式 [{pattern}] 编译失败: {err}"))?;
        Ok(Self {
            pattern: pattern.to_string(),
            regex: Arc::new(regex),
        })
    }

    /// 判断目标文本是否匹配预编译正则。
    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }
}

/// 编译期预解析的 IP / CIDR 网段匹配器（支持 IPv4 与 IPv6）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledCidr {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl CompiledCidr {
    /// 解析单个 IP 或 CIDR 字符串（如 `"10.0.0.0/8"`、`"192.168.1.1"`、`"2001:db8::/32"`）。
    ///
    /// # Errors
    /// IP 格式非法或前缀位数越界时返回中文错误。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("cidr_match 网段参数不能为空".to_string());
        }
        let (addr_str, prefix_opt) = match trimmed.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (trimmed, None),
        };
        let ip: IpAddr = addr_str
            .parse()
            .map_err(|err| format!("cidr_match 非法 IP 地址 [{raw}]: {err}"))?;

        match ip {
            IpAddr::V4(v4) => {
                let prefix = parse_prefix_len(prefix_opt, 32, raw)?;
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix = parse_prefix_len(prefix_opt, 128, raw)?;
                let mask = if prefix == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    /// 判断待检测 IP 字符串是否落入当前网段；IP 字符串非法时返回 `false`。
    #[inline]
    pub fn matches_ip_str(&self, ip_text: &str) -> bool {
        let Ok(ip) = ip_text.trim().parse::<IpAddr>() else {
            return false;
        };
        match (self, ip) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & *mask) == *network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & *mask) == *network,
            // 兼容 IPv4-mapped IPv6 地址（如 ::ffff:10.0.0.1）匹配 IPv4 网段
            (Self::V4 { network, mask }, IpAddr::V6(v6)) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4: Ipv4Addr| (u32::from(v4) & *mask) == *network),
            (Self::V6 { network, mask }, IpAddr::V4(v4)) => {
                let mapped: Ipv6Addr = v4.to_ipv6_mapped();
                (u128::from(mapped) & *mask) == *network
            }
        }
    }
}

fn parse_prefix_len(prefix_opt: Option<&str>, max_bits: u8, raw: &str) -> Result<u8, String> {
    match prefix_opt {
        None => Ok(max_bits),
        Some(p) => {
            let bits: u8 = p
                .parse()
                .map_err(|_| format!("cidr_match 前缀长度不是合法整数 [{raw}]"))?;
            if bits > max_bits {
                return Err(format!(
                    "cidr_match 前缀长度越界 [{raw}]（最大允许 {max_bits}）"
                ));
            }
            Ok(bits)
        }
    }
}

/// 编译期预解析的每日时间区间（支持跨午夜与 IANA 时区）。
#[derive(Debug, Clone)]
pub struct CompiledTimeRange {
    start_minute: u16,
    end_minute: u16,
    tz_name: String,
    tz: TimeZone,
}

impl PartialEq for CompiledTimeRange {
    fn eq(&self, other: &Self) -> bool {
        self.start_minute == other.start_minute
            && self.end_minute == other.end_minute
            && self.tz_name == other.tz_name
    }
}

impl Eq for CompiledTimeRange {}

impl CompiledTimeRange {
    /// 编译时间区间（`start` / `end` 格式为 `"HH:MM"`，`tz_opt` 为可选 IANA 时区名，默认 `"UTC"`）。
    ///
    /// # Errors
    /// 时间格式非法或时区不存在时返回中文错误。
    pub fn compile(start: &str, end: &str, tz_opt: Option<&str>) -> Result<Self, String> {
        let start_minute = parse_hh_mm(start, "起始时间")?;
        let end_minute = parse_hh_mm(end, "结束时间")?;
        let tz_name = tz_opt.unwrap_or("UTC").trim();
        if tz_name.is_empty() {
            return Err("time_in_range 时区名称不能为空".to_string());
        }
        let tz = if tz_name.eq_ignore_ascii_case("UTC") {
            TimeZone::UTC
        } else {
            TimeZone::get(tz_name)
                .map_err(|err| format!("time_in_range 无法识别的时区 [{tz_name}]: {err}"))?
        };
        Ok(Self {
            start_minute,
            end_minute,
            tz_name: tz_name.to_string(),
            tz,
        })
    }

    /// 判断给定 Unix 秒时间戳（为空时取当前系统时间）是否落入区间内（闭区间）。
    pub fn contains_unix_secs(&self, now_unix_secs: Option<i64>) -> bool {
        let ts = match now_unix_secs {
            Some(secs) => match Timestamp::from_second(secs) {
                Ok(t) => t,
                Err(_) => return false,
            },
            None => Timestamp::now(),
        };
        let zoned = ts.to_zoned_datetime(self.tz.clone());
        let minute = u16::from(zoned.hour() as u8) * 60 + u16::from(zoned.minute() as u8);
        if self.start_minute <= self.end_minute {
            minute >= self.start_minute && minute <= self.end_minute
        } else {
            // 跨午夜区间，例如 22:00 ~ 06:00
            minute >= self.start_minute || minute <= self.end_minute
        }
    }
}

fn parse_hh_mm(raw: &str, label: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err(format!(
            "time_in_range {label} 格式非法 [{raw}]，期望 HH:MM（如 09:00）"
        ));
    };
    if h_str.len() != 2 || m_str.len() != 2 {
        return Err(format!(
            "time_in_range {label} 格式非法 [{raw}]，小时和分钟均须为两位数字（如 09:05）"
        ));
    }
    let hour: u16 = h_str
        .parse()
        .map_err(|_| format!("time_in_range {label} 小时非法 [{raw}]"))?;
    let minute: u16 = m_str
        .parse()
        .map_err(|_| format!("time_in_range {label} 分钟非法 [{raw}]"))?;
    if hour > 23 || minute > 59 {
        return Err(format!(
            "time_in_range {label} 超出有效范围 00:00..=23:59 [{raw}]"
        ));
    }
    Ok(hour * 60 + minute)
}

/// 小写十六进制查找表，消除热路径 `write!` 格式化开销。
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 计算 `HMAC-SHA256(key = secret, data = message)` 并返回 64 位小写十六进制字符串。
pub fn eval_hmac_sha256(message: &str, secret: &str) -> String {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        // HMAC-SHA256 接受任意长度密钥，此分支仅作防御性兜底
        return String::new();
    };
    mac.update(message.as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut hex = vec![0u8; digest.len() * 2];
    for (idx, byte) in digest.iter().enumerate() {
        hex[idx * 2] = HEX_DIGITS[(byte >> 4) as usize];
        hex[idx * 2 + 1] = HEX_DIGITS[(byte & 0x0f) as usize];
    }
    // 字节均来自 ASCII 十六进制字符表，UTF-8 合法性由构造不变式保证
    String::from_utf8(hex).unwrap_or_default()
}

/// 常量时间字节切片比较，用于防止 HMAC 签名比对的时序侧信道泄漏。
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 对输入执行 Base64 解码（自动兼容标准 Base64 与 URL-Safe Base64，带或不带填充）。
///
/// 输入超长、解码失败或结果非合法 UTF-8 时安全返回空字符串。
pub fn eval_base64_decode(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DECODE_INPUT_BYTES {
        return String::new();
    }
    let decoded = STANDARD
        .decode(trimmed)
        .or_else(|_| STANDARD_NO_PAD.decode(trimmed))
        .or_else(|_| URL_SAFE.decode(trimmed))
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed));
    match decoded {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// 从 JWT 字符串中提取指定 claim（无验签纯 Payload 读取，支持可选 `Bearer ` 前缀与点分嵌套路径）。
///
/// # 安全说明
/// 本函数仅解析 JWT Payload 段，不执行签名校验；安全鉴权须由前置 `Jwt` 或 `ExtAuthz` 插件完成。
pub fn eval_jwt_claim(raw_token: &str, claim_path: &str) -> String {
    let trimmed = raw_token.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DECODE_INPUT_BYTES || claim_path.is_empty() {
        return String::new();
    }
    let token = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        trimmed[7..].trim()
    } else {
        trimmed
    };

    let mut segments = token.split('.');
    let _header = segments.next();
    let Some(payload_b64) = segments.next() else {
        return String::new();
    };
    // 要求至少具备 3 段标准 JWS 结构（header.payload.signature）
    if segments.next().is_none() || payload_b64.is_empty() {
        return String::new();
    }

    let Ok(payload_bytes) = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
    else {
        return String::new();
    };
    let Ok(json_val) = serde_json::from_slice::<Value>(&payload_bytes) else {
        return String::new();
    };

    // 优先直接按完整键名查找（兼容含点号的扁平 claim，如 "https://example.com/role"），
    // 未命中时再按点分路径逐层下钻（如 "user.tenant_id"）。
    let target = json_val.get(claim_path).or_else(|| {
        let mut cursor = &json_val;
        for part in claim_path.split('.') {
            cursor = cursor.get(part)?;
        }
        Some(cursor)
    });

    match target {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_regex_validates_and_matches() {
        let re = CompiledExprRegex::compile(r"^/api/v[0-9]+/users$").expect("合法正则应编译成功");
        assert!(re.is_match("/api/v2/users"));
        assert!(!re.is_match("/api/vx/users"));
        assert!(CompiledExprRegex::compile("").is_err());
        assert!(CompiledExprRegex::compile("[unclosed").is_err());
    }

    #[test]
    fn compiled_cidr_supports_ipv4_ipv6_and_mapped() {
        let v4 = CompiledCidr::parse("10.20.0.0/16").expect("合法 IPv4 CIDR 应解析成功");
        assert!(v4.matches_ip_str("10.20.3.4"));
        assert!(v4.matches_ip_str("::ffff:10.20.3.4"));
        assert!(!v4.matches_ip_str("10.21.0.1"));
        assert!(!v4.matches_ip_str("not-an-ip"));

        let v6 = CompiledCidr::parse("2001:db8::/32").expect("合法 IPv6 CIDR 应解析成功");
        assert!(v6.matches_ip_str("2001:db8:abcd::1"));
        assert!(!v6.matches_ip_str("2001:db9::1"));

        assert!(CompiledCidr::parse("10.0.0.1/33").is_err());
        assert!(CompiledCidr::parse("2001:db8::/129").is_err());
    }

    #[test]
    fn compiled_time_range_handles_normal_and_overnight_windows() {
        // 2026-06-01T01:30:00Z = Asia/Shanghai 09:30
        let ts_shanghai_0930 = "2026-06-01T01:30:00Z"
            .parse::<Timestamp>()
            .expect("解析时间戳应成功")
            .as_second();

        let day = CompiledTimeRange::compile("09:00", "18:00", Some("Asia/Shanghai"))
            .expect("合法工作时间区间应编译成功");
        assert!(day.contains_unix_secs(Some(ts_shanghai_0930)));

        let night = CompiledTimeRange::compile("22:00", "06:00", Some("Asia/Shanghai"))
            .expect("跨午夜时间区间应编译成功");
        assert!(!night.contains_unix_secs(Some(ts_shanghai_0930)));

        // 2026-06-01T15:30:00Z = Asia/Shanghai 23:30
        let ts_shanghai_2330 = "2026-06-01T15:30:00Z"
            .parse::<Timestamp>()
            .expect("解析时间戳应成功")
            .as_second();
        assert!(night.contains_unix_secs(Some(ts_shanghai_2330)));

        assert!(CompiledTimeRange::compile("25:00", "26:00", None).is_err());
        assert!(CompiledTimeRange::compile("09:00", "18:00", Some("Mars/Olympus")).is_err());
    }

    #[test]
    fn hmac_base64_and_jwt_claim_work_as_expected() {
        // RFC 4231 / 标准测试向量：HMAC-SHA256("The quick brown fox jumps over the lazy dog", "key")
        let mac = eval_hmac_sha256("The quick brown fox jumps over the lazy dog", "key");
        assert_eq!(
            mac,
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );

        assert_eq!(eval_base64_decode("SGVsbG8gR2FsYXg="), "Hello Galax");
        assert_eq!(eval_base64_decode("SGVsbG8gR2FsYXg"), "Hello Galax");
        assert_eq!(eval_base64_decode("!!!invalid!!!"), "");

        // 构造无签名测试 JWT：header={"alg":"HS256"}, payload={"sub":"u-100","role":"admin","org":{"id":42}}
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"u-100","role":"admin","org":{"id":42}}"#);
        let token = format!("Bearer {header}.{payload}.sig");

        assert_eq!(eval_jwt_claim(&token, "sub"), "u-100");
        assert_eq!(eval_jwt_claim(&token, "org.id"), "42");
        assert_eq!(eval_jwt_claim(&token, "missing"), "");
        assert_eq!(eval_jwt_claim("malformed-token", "sub"), "");

        assert!(constant_time_eq(mac.as_bytes(), mac.as_bytes()));
        assert!(!constant_time_eq(mac.as_bytes(), b"wrong"));
        assert!(!constant_time_eq(b"abcd", b"abce"));
    }
}
