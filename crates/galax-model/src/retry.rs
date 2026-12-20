//! 细粒度上游重试与弹性策略配置模型（支持路由级 > 服务级覆盖）。
//!
//! # 设计原理（Why）
//! 早期网关仅在 `fail_to_connect` 硬编码固定 2 次重试，无法区分幂等/非幂等方法、
//! 无法按上游状态码（如 502/503/504）或读超时重试，也缺乏指数退避与单请求总重试时间预算。
//! 将重试策略建模为强类型配置结构体并在配置加载边界完成合法性校验，使数据面编译期即可
//! 生成零堆分配的位掩码策略对象。

use serde::{Deserialize, Serialize};

/// 单次请求允许配置的最大重试次数上限。
pub const MAX_RETRY_ATTEMPTS: u8 = 10;
/// 初始退避间隔上限（毫秒）。
pub const MAX_RETRY_BACKOFF_MS: u64 = 30_000;
/// 指数退避封顶上限（毫秒）。
pub const MAX_RETRY_MAX_BACKOFF_MS: u64 = 60_000;
/// 单请求总重试时间预算上限（毫秒）。
pub const MAX_RETRY_TOTAL_BUDGET_MS: u64 = 300_000;

/// 细粒度上游重试配置（路由级优先于服务级）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    /// 是否启用上游重试（未配置时默认开启，仅对建连失败做兼容默认重试）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// 最大重试次数（不含首次请求，允许范围 `0..=10`；默认 `2`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u8>,
    /// 允许触发重试的 HTTP 方法白名单（如 `["GET", "HEAD", "OPTIONS"]`）。
    ///
    /// - 显式配置时，全部触发条件（含建连失败）均受该方法列表约束；
    /// - 未配置时，状态码/超时重试默认仅允许幂等方法 `GET` / `HEAD` / `OPTIONS`，
    ///   纯建连失败（未向任何上游发送请求字节）保持向后兼容放行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<String>>,
    /// 上游 TCP/TLS 建连失败时是否重试（默认 `true`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_connect: Option<bool>,
    /// 上游读/写超时或连接中断时是否重试（默认 `false`，受幂等方法与 body 重试缓冲完整性约束）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_timeout: Option<bool>,
    /// 命中指定上游 HTTP 状态码时触发重试（如 `[502, 503, 504]`，允许范围 `400..=599`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_status: Option<Vec<u16>>,
    /// 命中指定上游 gRPC 状态码时触发重试（如 `[14]` 表示 UNAVAILABLE，允许范围 `1..=16`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_grpc_status: Option<Vec<u8>>,
    /// 首次重试前的初始退避间隔（毫秒，默认 `0` 立即重试；后续按 `backoff_ms * 2^(n-1)` 指数退避）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_ms: Option<u64>,
    /// 指数退避单次等待上限（毫秒，默认 `1000`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_ms: Option<u64>,
    /// 单请求从进入网关起允许消耗的最大重试时间预算（毫秒）；超出预算立即终止后续重试。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_budget_ms: Option<u64>,
}

impl RetryConfig {
    /// 校验重试配置字段的合法范围。
    ///
    /// # Errors
    /// 当重试次数、状态码、方法名或退避/预算时间超出合法范围时返回中文错误描述。
    pub fn validate(&self, owner: &str) -> Result<(), String> {
        if let Some(max_retries) = self.max_retries
            && max_retries > MAX_RETRY_ATTEMPTS
        {
            return Err(format!(
                "{owner} 的 retry.max_retries ({max_retries}) 超过上限 {MAX_RETRY_ATTEMPTS}"
            ));
        }
        if let Some(ref methods) = self.methods {
            if methods.is_empty() {
                return Err(format!("{owner} 的 retry.methods 不能为空列表"));
            }
            for method in methods {
                let trimmed = method.trim();
                if trimmed.is_empty()
                    || !trimmed
                        .bytes()
                        .all(|b| b.is_ascii_alphabetic() || b == b'-')
                {
                    return Err(format!(
                        "{owner} 的 retry.methods 包含非法 HTTP 方法 [{method}]"
                    ));
                }
            }
        }
        if let Some(ref statuses) = self.on_status {
            for &code in statuses {
                if !(400..=599).contains(&code) {
                    return Err(format!(
                        "{owner} 的 retry.on_status 包含非法状态码 [{code}]，仅支持 400..=599"
                    ));
                }
            }
        }
        if let Some(ref grpc_statuses) = self.on_grpc_status {
            for &code in grpc_statuses {
                if !(1..=16).contains(&code) {
                    return Err(format!(
                        "{owner} 的 retry.on_grpc_status 包含非法 gRPC 状态码 [{code}]，仅支持 1..=16"
                    ));
                }
            }
        }
        if let Some(backoff_ms) = self.backoff_ms
            && backoff_ms > MAX_RETRY_BACKOFF_MS
        {
            return Err(format!(
                "{owner} 的 retry.backoff_ms ({backoff_ms}) 超过上限 {MAX_RETRY_BACKOFF_MS}"
            ));
        }
        if let Some(max_backoff_ms) = self.max_backoff_ms {
            if max_backoff_ms > MAX_RETRY_MAX_BACKOFF_MS {
                return Err(format!(
                    "{owner} 的 retry.max_backoff_ms ({max_backoff_ms}) 超过上限 {MAX_RETRY_MAX_BACKOFF_MS}"
                ));
            }
            if let Some(backoff_ms) = self.backoff_ms
                && max_backoff_ms < backoff_ms
            {
                return Err(format!(
                    "{owner} 的 retry.max_backoff_ms ({max_backoff_ms}) 不得小于 backoff_ms ({backoff_ms})"
                ));
            }
        }
        if let Some(total_budget_ms) = self.total_budget_ms
            && !(1..=MAX_RETRY_TOTAL_BUDGET_MS).contains(&total_budget_ms)
        {
            return Err(format!(
                "{owner} 的 retry.total_budget_ms ({total_budget_ms}) 必须在 1..={MAX_RETRY_TOTAL_BUDGET_MS} 范围内"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_retry_config_passes_validation() {
        let cfg = RetryConfig {
            enabled: Some(true),
            max_retries: Some(3),
            methods: Some(vec!["GET".to_string(), "HEAD".to_string()]),
            on_connect: Some(true),
            on_timeout: Some(true),
            on_status: Some(vec![502, 503, 504]),
            on_grpc_status: Some(vec![4, 14]),
            backoff_ms: Some(50),
            max_backoff_ms: Some(500),
            total_budget_ms: Some(3000),
        };
        assert!(cfg.validate("路由 r1").is_ok());
    }

    #[test]
    fn invalid_retry_config_values_are_rejected() {
        let bad_retries = RetryConfig {
            max_retries: Some(11),
            ..Default::default()
        };
        assert!(bad_retries.validate("路由 r1").is_err());

        let bad_status = RetryConfig {
            on_status: Some(vec![200]),
            ..Default::default()
        };
        assert!(bad_status.validate("路由 r1").is_err());

        let bad_backoff = RetryConfig {
            backoff_ms: Some(500),
            max_backoff_ms: Some(100),
            ..Default::default()
        };
        assert!(bad_backoff.validate("路由 r1").is_err());

        let bad_budget = RetryConfig {
            total_budget_ms: Some(0),
            ..Default::default()
        };
        assert!(bad_budget.validate("路由 r1").is_err());

        let bad_grpc_zero = RetryConfig {
            on_grpc_status: Some(vec![0]),
            ..Default::default()
        };
        assert!(bad_grpc_zero.validate("路由 r1").is_err());

        let bad_grpc_overflow = RetryConfig {
            on_grpc_status: Some(vec![17]),
            ..Default::default()
        };
        assert!(bad_grpc_overflow.validate("路由 r1").is_err());
    }
}
