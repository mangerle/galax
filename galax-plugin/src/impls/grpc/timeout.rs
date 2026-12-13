use std::time::Duration;

/// 解析 `grpc-timeout` 头部格式为 `Duration`。
///
/// 格式规范：数字 + 单位字符
/// - 'H': 小时 (Hours)
/// - 'M': 分钟 (Minutes)
/// - 'S': 秒 (Seconds)
/// - 'm': 毫秒 (Milliseconds)
/// - 'u': 微秒 (Microseconds)
/// - 'n': 纳秒 (Nanoseconds)
pub fn parse_grpc_timeout(val: &str) -> Option<Duration> {
    let trimmed = val.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }

    let (num_str, unit_char) = trimmed.split_at(trimmed.len() - 1);
    let count: u64 = num_str.parse().ok()?;

    match unit_char.as_bytes().first().copied()? {
        b'H' => Some(Duration::from_secs(count.saturating_mul(3600))),
        b'M' => Some(Duration::from_secs(count.saturating_mul(60))),
        b'S' => Some(Duration::from_secs(count)),
        b'm' => Some(Duration::from_millis(count)),
        b'u' => Some(Duration::from_micros(count)),
        b'n' => Some(Duration::from_nanos(count)),
        _ => None,
    }
}
