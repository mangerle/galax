//! 编译期上游重试与弹性策略（零分配热路径判定、指数退避与单请求时间预算）。
//!
//! # 设计原理（Why）
//! 将路由级/服务级 [`RetryConfig`] 在代际编译阶段预编译为紧凑的 [`CompiledRetryPolicy`]：
//! - HTTP 方法白名单编译为 `u16` 位掩码，热路径 O(1) 按位判定；
//! - 区分建连前失败（尚未向任何上游发送请求字节）与代理中失败（超时/状态码），默认仅对
//!   幂等方法 `GET/HEAD/OPTIONS` 允许超时与状态码重试，防止非幂等写请求重复执行；
//! - 单请求重试时间预算基于 `request_start.elapsed() + next_backoff < total_budget` 严格门控，
//!   避免级联重试放大尾延迟与上游雪崩。

use std::time::Duration;

use galax_model::RetryConfig;
use pingora::http::ResponseHeader;

const METHOD_GET: u16 = 1 << 0;
const METHOD_POST: u16 = 1 << 1;
const METHOD_PUT: u16 = 1 << 2;
const METHOD_DELETE: u16 = 1 << 3;
const METHOD_PATCH: u16 = 1 << 4;
const METHOD_HEAD: u16 = 1 << 5;
const METHOD_OPTIONS: u16 = 1 << 6;
const METHOD_CONNECT: u16 = 1 << 7;
const METHOD_TRACE: u16 = 1 << 8;

/// 默认允许超时/状态码重试的幂等 HTTP 方法集合（GET / HEAD / OPTIONS）。
const DEFAULT_IDEMPOTENT_MASK: u16 = METHOD_GET | METHOD_HEAD | METHOD_OPTIONS;
/// 兼容历史默认行为的建连重试次数上限。
const DEFAULT_MAX_RETRIES: u8 = 2;
/// 指数退避默认封顶时间（毫秒）。
const DEFAULT_MAX_BACKOFF_MS: u64 = 1000;

/// 触发上游重试评估的原因分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryTrigger {
    /// 上游 TCP/TLS 建连失败（尚未向目标上游发送任何请求字节）。
    Connect,
    /// 上游读写超时或连接中断。
    Timeout,
    /// 上游返回命中白名单的 HTTP 状态码（如 502/503/504）。
    Status(u16),
    /// 上游返回命中白名单的 gRPC 状态码（如 `14` UNAVAILABLE）。
    GrpcStatus(u8),
    /// 复用连接池旧连接遭遇对端关闭（Pingora `RetryType::ReusedOnly`）。
    ReusedConnection,
}

/// 上游响应阶段批准的状态码重试触发源（HTTP 状态码或 gRPC 状态码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusRetryTrigger {
    /// 命中白名单的 HTTP 状态码（如 502/503/504）。
    Http(u16),
    /// 命中白名单的 gRPC 状态码（如 `14` UNAVAILABLE）。
    Grpc(u8),
}

/// 跨 `upstream_response_filter` -> `error_while_proxy` -> `upstream_peer` 回调流转的显式重试阶段。
///
/// # 设计原理（Why）
/// 将原先平铺在 `ColdCtx` 中的退避时长、HTTP 状态码与 gRPC 状态码三个松散 `Option` 字段收敛为
/// 互斥状态机枚举，并让 `upstream_response_filter` 在首次判定通过时直接把算好的 `backoff` 与
/// `max_retries` 封入 `ApprovedStatusRetry`，供 `error_while_proxy` 直接消费，彻底消除两次
/// `decide_retry` 在时间预算边界上引发的 500 竞态。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum RetryPhase {
    /// 空闲态：当前无待消费的重试触发信号或退避等待。
    #[default]
    Idle,
    /// `upstream_response_filter` 已完成唯一一次状态码重试决策，等待 `error_while_proxy` 直接消费。
    ApprovedStatusRetry {
        trigger: StatusRetryTrigger,
        backoff: Duration,
        max_retries: u8,
    },
    /// 已获批执行下一次重试，等待 `upstream_peer` 消费并执行退避睡眠。
    AwaitingBackoff(Duration),
}

/// 单次请求的冷路径重试状态载体（按需随 `ColdCtx` 堆分配，单源管理重试计数、失败实例与跨钩子阶段）。
#[derive(Debug, Default)]
pub struct RetryState {
    retry_count: u8,
    failed_instances: Vec<String>,
    phase: RetryPhase,
}

impl RetryState {
    /// 返回当前请求已执行的上游重试次数。
    #[inline]
    pub(crate) fn retry_count(&self) -> u8 {
        self.retry_count
    }

    /// 返回本请求已排除的失败实例 ID 切片。
    #[inline]
    pub(crate) fn failed_instances(&self) -> &[String] {
        self.failed_instances.as_slice()
    }

    /// 在 `upstream_response_filter` 批准一次状态码重试并锁定退避时长与上限。
    #[inline]
    pub(crate) fn approve_status_retry(
        &mut self,
        trigger: StatusRetryTrigger,
        backoff: Duration,
        max_retries: u8,
    ) {
        self.phase = RetryPhase::ApprovedStatusRetry {
            trigger,
            backoff,
            max_retries,
        };
    }

    /// 取出 `upstream_response_filter` 已批准的状态码重试决策，并将阶段复位为 `Idle`。
    #[inline]
    pub(crate) fn take_approved_status_retry(
        &mut self,
    ) -> Option<(StatusRetryTrigger, Duration, u8)> {
        match std::mem::take(&mut self.phase) {
            RetryPhase::ApprovedStatusRetry {
                trigger,
                backoff,
                max_retries,
            } => Some((trigger, backoff, max_retries)),
            other => {
                self.phase = other;
                None
            }
        }
    }

    /// 提交一次获批的重试：递增重试次数、记录失败实例（若有）并写入下次选点前的退避时长。
    pub(crate) fn record_attempt(
        &mut self,
        failed_instance: Option<String>,
        backoff: Duration,
    ) -> u8 {
        self.retry_count = self.retry_count.saturating_add(1);
        if let Some(id) = failed_instance {
            self.failed_instances.push(id);
        }
        self.phase = if backoff.is_zero() {
            RetryPhase::Idle
        } else {
            RetryPhase::AwaitingBackoff(backoff)
        };
        self.retry_count
    }

    /// 取出下次选点前需等待的退避时长，并将阶段复位为 `Idle`。
    #[inline]
    pub(crate) fn take_backoff(&mut self) -> Option<Duration> {
        match std::mem::take(&mut self.phase) {
            RetryPhase::AwaitingBackoff(d) => Some(d),
            other => {
                self.phase = other;
                None
            }
        }
    }
}

/// 编译期固化的上游重试策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompiledRetryPolicy {
    enabled: bool,
    max_retries: u8,
    on_connect: bool,
    on_timeout: bool,
    method_mask: u16,
    enforce_method_on_connect: bool,
    on_status: Vec<u16>,
    on_grpc_status_mask: u32,
    backoff_ms: u64,
    max_backoff_ms: u64,
    total_budget: Option<Duration>,
}

impl Default for CompiledRetryPolicy {
    /// 默认兼容策略：启用最多 2 次建连失败重试，不开启超时与状态码重试。
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: DEFAULT_MAX_RETRIES,
            on_connect: true,
            on_timeout: false,
            method_mask: DEFAULT_IDEMPOTENT_MASK,
            enforce_method_on_connect: false,
            on_status: Vec::new(),
            on_grpc_status_mask: 0,
            backoff_ms: 0,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            total_budget: None,
        }
    }
}

impl CompiledRetryPolicy {
    /// 将配置模型编译为热路径零解析的策略对象。
    pub(crate) fn from_config(cfg: &RetryConfig) -> Self {
        let (method_mask, enforce_method_on_connect) = match cfg.methods.as_deref() {
            Some(list) => {
                let mut mask = 0u16;
                for m in list {
                    if let Some(bit) = method_bit(m.trim()) {
                        mask |= bit;
                    }
                }
                (mask, true)
            }
            None => (DEFAULT_IDEMPOTENT_MASK, false),
        };
        let mut on_status = cfg.on_status.clone().unwrap_or_default();
        on_status.sort_unstable();
        on_status.dedup();
        let mut on_grpc_status_mask = 0u32;
        if let Some(grpc_codes) = cfg.on_grpc_status.as_deref() {
            for &code in grpc_codes {
                if (1..=16).contains(&code) {
                    on_grpc_status_mask |= 1u32 << code;
                }
            }
        }
        let backoff_ms = cfg.backoff_ms.unwrap_or(0);
        let max_backoff_ms = cfg
            .max_backoff_ms
            .unwrap_or(DEFAULT_MAX_BACKOFF_MS)
            .max(backoff_ms);

        Self {
            enabled: cfg.enabled.unwrap_or(true),
            max_retries: cfg.max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            on_connect: cfg.on_connect.unwrap_or(true),
            on_timeout: cfg.on_timeout.unwrap_or(false),
            method_mask,
            enforce_method_on_connect,
            on_status,
            on_grpc_status_mask,
            backoff_ms,
            max_backoff_ms,
            total_budget: cfg.total_budget_ms.map(Duration::from_millis),
        }
    }

    /// 是否配置了任意状态码（HTTP 或 gRPC）重试规则（用于 `upstream_response_filter` 零开销短路）。
    #[inline]
    pub(crate) fn has_status_retry(&self) -> bool {
        self.enabled
            && self.max_retries > 0
            && (!self.on_status.is_empty() || self.on_grpc_status_mask != 0)
    }

    /// 返回允许的最大重试次数（用于日志展示）。
    #[inline]
    pub(crate) fn max_retries(&self) -> u8 {
        self.max_retries
    }

    /// 判断 HTTP 方法是否在重试白名单内。
    #[inline]
    pub(crate) fn allows_method(&self, method: &str) -> bool {
        method_bit(method).is_some_and(|bit| (self.method_mask & bit) != 0)
    }

    /// 判断 HTTP 状态码是否命中状态码重试白名单。
    #[inline]
    pub(crate) fn matches_status(&self, status: u16) -> bool {
        self.on_status.binary_search(&status).is_ok()
    }

    /// 判断 gRPC 状态码是否命中 gRPC 重试白名单（O(1) 位掩码查找）。
    #[inline]
    pub(crate) fn matches_grpc_status(&self, code: u8) -> bool {
        (1..=16).contains(&code) && (self.on_grpc_status_mask & (1u32 << code)) != 0
    }

    /// 计算第 `next_attempt` 次重试（1-indexed）的指数退避时长。
    #[inline]
    pub(crate) fn compute_backoff(&self, next_attempt: u8) -> Duration {
        if self.backoff_ms == 0 {
            return Duration::ZERO;
        }
        let shift = u32::from(next_attempt.saturating_sub(1).min(10));
        let delay_ms = self
            .backoff_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_backoff_ms);
        Duration::from_millis(delay_ms)
    }

    /// 基于上游响应头评估是否触发状态码重试（统一收口 HTTP 状态码与 gRPC Trailers-Only `grpc-status` 判定）。
    pub(crate) fn evaluate_response_header(
        &self,
        upstream_response: &ResponseHeader,
        method: &str,
        current_retries: u8,
        elapsed: Duration,
    ) -> Option<(StatusRetryTrigger, Duration, u8)> {
        let status = upstream_response.status.as_u16();
        if let Some(backoff) = self.decide_retry(
            RetryTrigger::Status(status),
            method,
            current_retries,
            elapsed,
        ) {
            return Some((StatusRetryTrigger::Http(status), backoff, self.max_retries));
        }
        // gRPC Trailers-Only 响应头携带 grpc-status（HTTP 200 但业务失败）时按 gRPC 重试策略触发
        if self.on_grpc_status_mask != 0
            && let Some(grpc_code) = upstream_response
                .headers
                .get("grpc-status")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u8>().ok())
            && let Some(backoff) = self.decide_retry(
                RetryTrigger::GrpcStatus(grpc_code),
                method,
                current_retries,
                elapsed,
            )
        {
            return Some((
                StatusRetryTrigger::Grpc(grpc_code),
                backoff,
                self.max_retries,
            ));
        }
        None
    }

    /// 评估当前错误是否允许执行下一次重试；允许时返回需要等待的退避时长。
    pub(crate) fn decide_retry(
        &self,
        trigger: RetryTrigger,
        method: &str,
        current_retries: u8,
        elapsed: Duration,
    ) -> Option<Duration> {
        if !self.enabled || current_retries >= self.max_retries {
            return None;
        }
        let allowed = match trigger {
            RetryTrigger::Connect => {
                self.on_connect && (!self.enforce_method_on_connect || self.allows_method(method))
            }
            RetryTrigger::Timeout => self.on_timeout && self.allows_method(method),
            RetryTrigger::Status(code) => self.matches_status(code) && self.allows_method(method),
            RetryTrigger::GrpcStatus(code) => {
                let method_ok = if self.enforce_method_on_connect {
                    self.allows_method(method)
                } else {
                    method.eq_ignore_ascii_case("POST") || self.allows_method(method)
                };
                self.matches_grpc_status(code) && method_ok
            }
            RetryTrigger::ReusedConnection => self.allows_method(method),
        };
        if !allowed {
            return None;
        }
        let backoff = self.compute_backoff(current_retries.saturating_add(1));
        if let Some(budget) = self.total_budget
            && elapsed.saturating_add(backoff) >= budget
        {
            return None;
        }
        Some(backoff)
    }
}

#[inline]
fn method_bit(method: &str) -> Option<u16> {
    let bytes = method.as_bytes();
    let first = bytes.first()?.to_ascii_uppercase();
    match (bytes.len(), first) {
        (3, b'G') if method.eq_ignore_ascii_case("GET") => Some(METHOD_GET),
        (3, b'P') if method.eq_ignore_ascii_case("PUT") => Some(METHOD_PUT),
        (4, b'P') if method.eq_ignore_ascii_case("POST") => Some(METHOD_POST),
        (4, b'H') if method.eq_ignore_ascii_case("HEAD") => Some(METHOD_HEAD),
        (5, b'P') if method.eq_ignore_ascii_case("PATCH") => Some(METHOD_PATCH),
        (5, b'T') if method.eq_ignore_ascii_case("TRACE") => Some(METHOD_TRACE),
        (6, b'D') if method.eq_ignore_ascii_case("DELETE") => Some(METHOD_DELETE),
        (7, b'O') if method.eq_ignore_ascii_case("OPTIONS") => Some(METHOD_OPTIONS),
        (7, b'C') if method.eq_ignore_ascii_case("CONNECT") => Some(METHOD_CONNECT),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_keeps_connect_retry_and_blocks_status_timeout_retry() {
        let policy = CompiledRetryPolicy::default();
        assert_eq!(
            policy.decide_retry(RetryTrigger::Connect, "POST", 0, Duration::ZERO),
            Some(Duration::ZERO)
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::Connect, "POST", 2, Duration::ZERO),
            None
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::Status(503), "GET", 0, Duration::ZERO),
            None
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::Timeout, "GET", 0, Duration::ZERO),
            None
        );
    }

    #[test]
    fn status_and_timeout_retry_enforce_idempotent_methods_backoff_and_budget() {
        let policy = CompiledRetryPolicy::from_config(&RetryConfig {
            enabled: Some(true),
            max_retries: Some(3),
            methods: None,
            on_connect: Some(true),
            on_timeout: Some(true),
            on_status: Some(vec![503, 502, 504]),
            on_grpc_status: None,
            backoff_ms: Some(50),
            max_backoff_ms: Some(150),
            total_budget_ms: Some(300),
        });

        // 幂等方法 GET/HEAD/OPTIONS 允许状态码与超时重试，并按指数退避封顶
        assert_eq!(
            policy.decide_retry(
                RetryTrigger::Status(503),
                "GET",
                0,
                Duration::from_millis(10)
            ),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::Timeout, "HEAD", 1, Duration::from_millis(70)),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            policy.decide_retry(
                RetryTrigger::Status(504),
                "OPTIONS",
                2,
                Duration::from_millis(100)
            ),
            Some(Duration::from_millis(150))
        );
        // 超出时间预算立即拒绝重试
        assert_eq!(
            policy.decide_retry(
                RetryTrigger::Status(502),
                "GET",
                2,
                Duration::from_millis(200)
            ),
            None
        );
        // 非幂等方法 POST 禁止状态码与超时重试
        assert_eq!(
            policy.decide_retry(RetryTrigger::Status(503), "POST", 0, Duration::ZERO),
            None
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::Timeout, "POST", 0, Duration::ZERO),
            None
        );
    }

    #[test]
    fn explicit_methods_also_gate_connect_retries() {
        let policy = CompiledRetryPolicy::from_config(&RetryConfig {
            methods: Some(vec!["GET".to_string()]),
            on_connect: Some(true),
            ..Default::default()
        });
        assert!(
            policy
                .decide_retry(RetryTrigger::Connect, "GET", 0, Duration::ZERO)
                .is_some()
        );
        assert!(
            policy
                .decide_retry(RetryTrigger::Connect, "POST", 0, Duration::ZERO)
                .is_none()
        );
    }

    #[test]
    fn grpc_status_retry_allows_post_by_default_and_matches_mask() {
        let policy = CompiledRetryPolicy::from_config(&RetryConfig {
            max_retries: Some(2),
            on_grpc_status: Some(vec![14, 4]),
            backoff_ms: Some(25),
            ..Default::default()
        });
        assert!(policy.has_status_retry());
        assert_eq!(
            policy.decide_retry(RetryTrigger::GrpcStatus(14), "POST", 0, Duration::ZERO),
            Some(Duration::from_millis(25))
        );
        assert_eq!(
            policy.decide_retry(RetryTrigger::GrpcStatus(7), "POST", 0, Duration::ZERO),
            None
        );
    }
}
