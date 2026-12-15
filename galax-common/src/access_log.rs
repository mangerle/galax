//! 访问日志 Query 参数脱敏策略与 URI 格式化。
//!
//! 策略由启动日志配置统一设置，供数据面访问日志与共享日志初始化复用；
//! 放在无 Pingora 的 `galax-common` 中，避免独立控制台为了初始化日志依赖网关核心。

use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};

use galax_model::logging::AccessLogQueryPolicy;

const QUERY_POLICY_FULL: u8 = 0;
const QUERY_POLICY_REDACTED: u8 = 1;
const QUERY_POLICY_NONE: u8 = 2;
static ACCESS_LOG_QUERY_POLICY: AtomicU8 = AtomicU8::new(QUERY_POLICY_REDACTED);
const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "access_token",
    "api_key",
    "apikey",
    "auth",
    "authorization",
    "code",
    "credential",
    "jwt",
    "key",
    "password",
    "passwd",
    "secret",
    "sig",
    "signature",
    "token",
];

/// 配置访问日志 Query 参数记录策略。
pub fn set_access_log_query_policy(policy: AccessLogQueryPolicy) {
    let raw = match policy {
        AccessLogQueryPolicy::Full => QUERY_POLICY_FULL,
        AccessLogQueryPolicy::Redacted => QUERY_POLICY_REDACTED,
        AccessLogQueryPolicy::None => QUERY_POLICY_NONE,
    };
    ACCESS_LOG_QUERY_POLICY.store(raw, Ordering::Relaxed);
}

/// 按启动配置策略转换访问日志中的路径与 Query。
pub fn access_log_uri(path_and_query: &str) -> Cow<'_, str> {
    let Some((path, query)) = path_and_query.split_once('?') else {
        return Cow::Borrowed(path_and_query);
    };
    match ACCESS_LOG_QUERY_POLICY.load(Ordering::Relaxed) {
        QUERY_POLICY_FULL => Cow::Borrowed(path_and_query),
        QUERY_POLICY_NONE => Cow::Borrowed(path),
        _ => Cow::Owned(format!("{path}?{}", redact_query(query))),
    }
}

/// 对敏感 Query 键值脱敏，保留参数顺序和非敏感参数原文。
fn redact_query(query: &str) -> String {
    let mut redacted = String::with_capacity(query.len());
    for (index, pair) in query.split('&').enumerate() {
        if index > 0 {
            redacted.push('&');
        }
        let (raw_key, _) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_key = galax_model::url_util::percent_decode(raw_key);
        if SENSITIVE_QUERY_KEYS
            .iter()
            .any(|sensitive| decoded_key.trim().eq_ignore_ascii_case(sensitive))
        {
            redacted.push_str(raw_key);
            redacted.push_str("=******");
        } else {
            redacted.push_str(pair);
        }
    }
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    static QUERY_POLICY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn redacted_policy_masks_sensitive_and_encoded_keys() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::Redacted);
        let uri = access_log_uri("/api?token=secret&name=alice&to%6Ben=abc&empty=");
        assert_eq!(uri, "/api?token=******&name=alice&to%6Ben=******&empty=");
    }

    #[test]
    fn none_policy_drops_query_but_keeps_path() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::None);
        let uri = access_log_uri("/api?token=secret");
        assert_eq!(uri, "/api");
    }

    #[test]
    fn full_policy_preserves_query() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::Full);
        let uri = access_log_uri("/api?token=secret&name=alice");
        assert_eq!(uri, "/api?token=secret&name=alice");
    }
}
