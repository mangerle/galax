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
    if trimmed.is_empty() {
        return None;
    }

    let (num_str, unit_char) = trimmed.split_at(trimmed.len() - 1);
    let count: u64 = num_str.parse().ok()?;

    match unit_char.chars().next()? {
        'H' => Some(Duration::from_secs(count.saturating_mul(3600))),
        'M' => Some(Duration::from_secs(count.saturating_mul(60))),
        'S' => Some(Duration::from_secs(count)),
        'm' => Some(Duration::from_millis(count)),
        'u' => Some(Duration::from_micros(count)),
        'n' => Some(Duration::from_nanos(count)),
        _ => None,
    }
}

/// 将 `Duration` 格式化为标准的 `grpc-timeout` 头部字符串（如 "500m" 或 "10S"）
pub fn format_grpc_timeout(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis >= 1000 && millis.is_multiple_of(1000) {
        format!("{}S", duration.as_secs())
    } else {
        format!("{}m", millis)
    }
}
