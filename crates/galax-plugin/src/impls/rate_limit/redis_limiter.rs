//! 基于 Redis 原子 Lua 脚本的分布式限流器（支持令牌桶 / 滑动窗口 / 预热 / 有界排队 / 批量预支）。
//!
//! # 设计原理（Why）
//! - 4 段 Lua 脚本外置于 `scripts/*.lua` 并经 `include_str!` 编译期嵌入，兼顾可维护性与零磁盘 I/O；
//! - 全部时间计算统一使用 Redis 服务端 `TIME`，消除多网关节点时钟漂移导致的配额抖动；
//! - 键格式采用 `rl:<namespace>:<dim>:<key>`（`Header` 维度 `<dim>` 保留具体小写请求头名，防止同 `namespace` 跨头碰撞）；
//! - 批量预支缓存复用 `ShardedBoundedCache::get_or_init_with_buf` 线程本地缓冲查表，快路径命中零堆分配；
//! - `local_fallback` 仅在 `FallbackLocal` 策略下按需构造并复用 [`LocalLimiterStore`]，与本地模式 100% 语义对齐。

use std::borrow::Cow;
use std::fmt::Write;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use galax_common::bounded_cache::ShardedBoundedCache;
use galax_plugin_schema::rate_limit::{
    AlgorithmSpec, RateLimitBehavior, RedisFailurePolicy, RedisRateLimitMode,
};

use super::LocalLimiterStore;
use super::limiter::{Limiter, RateLimitDecision};
use crate::redis::{RedisRateLimitReply, RedisScript, RedisService};

const TOKEN_BUCKET_LUA: &str = include_str!("scripts/token_bucket.lua");
const SLIDING_WINDOW_LUA: &str = include_str!("scripts/sliding_window.lua");
const TOKEN_BUCKET_WARM_UP_LUA: &str = include_str!("scripts/warm_up.lua");
const TOKEN_BUCKET_QUEUE_LUA: &str = include_str!("scripts/queue.lua");

/// 栈上定长 Lua 脚本参数数组（最多 5 个整型参数，避免每请求堆分配 `Vec<i64>`）。
struct ScriptArgs {
    values: [i64; 5],
    len: usize,
}

impl ScriptArgs {
    #[inline]
    fn three(a: i64, b: i64, c: i64) -> Self {
        Self {
            values: [a, b, c, 0, 0],
            len: 3,
        }
    }

    #[inline]
    fn four(a: i64, b: i64, c: i64, d: i64) -> Self {
        Self {
            values: [a, b, c, d, 0],
            len: 4,
        }
    }

    #[inline]
    fn five(a: i64, b: i64, c: i64, d: i64, e: i64) -> Self {
        Self {
            values: [a, b, c, d, e],
            len: 5,
        }
    }

    #[inline]
    fn as_slice(&self) -> &[i64] {
        &self.values[..self.len]
    }
}

fn compute_sha1_hex(source: &str) -> String {
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, source.as_bytes());
    let mut out = String::with_capacity(hash.as_ref().len() * 2);
    for b in hash.as_ref() {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn cached_script(cell: &'static OnceLock<String>, source: &'static str) -> RedisScript<'static> {
    let sha1 = cell.get_or_init(|| compute_sha1_hex(source));
    RedisScript {
        sha1: sha1.as_str(),
        source,
    }
}

fn token_bucket_script() -> RedisScript<'static> {
    static SHA1: OnceLock<String> = OnceLock::new();
    cached_script(&SHA1, TOKEN_BUCKET_LUA)
}

fn sliding_window_script() -> RedisScript<'static> {
    static SHA1: OnceLock<String> = OnceLock::new();
    cached_script(&SHA1, SLIDING_WINDOW_LUA)
}

fn warm_up_script() -> RedisScript<'static> {
    static SHA1: OnceLock<String> = OnceLock::new();
    cached_script(&SHA1, TOKEN_BUCKET_WARM_UP_LUA)
}

fn queue_script() -> RedisScript<'static> {
    static SHA1: OnceLock<String> = OnceLock::new();
    cached_script(&SHA1, TOKEN_BUCKET_QUEUE_LUA)
}

/// 批量预支模式下的本地原子余量桶。
struct BatchQuotaBucket {
    remaining: AtomicU64,
}

impl BatchQuotaBucket {
    fn new(initial: u64) -> Self {
        Self {
            remaining: AtomicU64::new(initial),
        }
    }

    fn try_take(&self, cost: u64) -> bool {
        let mut cur = self.remaining.load(Ordering::Relaxed);
        loop {
            if cur < cost {
                return false;
            }
            match self.remaining.compare_exchange_weak(
                cur,
                cur - cost,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn add(&self, amount: u64) {
        self.remaining.fetch_add(amount, Ordering::Release);
    }
}

/// 将 `(key_dim, key)` 无歧义写入线程本地缓冲（使用 `\0` 分隔符），避免 `(String, String)` 堆分配。
#[inline]
fn write_batch_key(buf: &mut String, key_dim: &str, key: &str) {
    buf.reserve(key_dim.len().saturating_add(1).saturating_add(key.len()));
    buf.push_str(key_dim);
    buf.push('\0');
    buf.push_str(key);
}

/// 分布式限流请求键上下文（同时服务于 Redis 键拼装与 `FallbackLocal` 同构本地降级）。
pub(super) struct RedisAcquireKey<'a> {
    pub(super) key_dim: &'a str,
    pub(super) key: &'a str,
    pub(super) ip: Option<IpAddr>,
}

/// Redis 分布式限流运行时状态。
pub(super) struct RedisRateLimitBackend {
    redis: Option<Arc<dyn RedisService>>,
    namespace: String,
    algorithm: AlgorithmSpec,
    behavior: RateLimitBehavior,
    timeout: Duration,
    failure_policy: RedisFailurePolicy,
    mode: RedisRateLimitMode,
    /// 仅在 `failure_policy == FallbackLocal` 时按需构建，与单机存储同构（Global 无锁单桶 / Ip 按 `IpAddr`）。
    local_fallback: Option<LocalLimiterStore>,
    /// 批量预支缓存键采用 `"{key_dim}\0{key}"`，配合 `get_or_init_with_buf` 实现快路径零堆分配。
    batch_buckets: Option<ShardedBoundedCache<String, BatchQuotaBucket>>,
}

/// Redis 分布式限流后端构造参数。
pub(super) struct RedisRateLimitOptions {
    pub(super) redis: Option<Arc<dyn RedisService>>,
    pub(super) namespace: String,
    pub(super) algorithm: AlgorithmSpec,
    pub(super) behavior: RateLimitBehavior,
    pub(super) timeout_ms: u64,
    pub(super) failure_policy: RedisFailurePolicy,
    pub(super) mode: RedisRateLimitMode,
    pub(super) local_fallback: Option<LocalLimiterStore>,
    pub(super) max_entries: u64,
    pub(super) idle_ttl: Duration,
}

impl RedisRateLimitBackend {
    pub(super) fn new(opts: RedisRateLimitOptions) -> Self {
        let batch_buckets = matches!(opts.mode, RedisRateLimitMode::Batch { .. })
            .then(|| ShardedBoundedCache::new(opts.max_entries, opts.idle_ttl));
        Self {
            redis: opts.redis,
            namespace: opts.namespace,
            algorithm: opts.algorithm,
            behavior: opts.behavior,
            timeout: Duration::from_millis(opts.timeout_ms),
            failure_policy: opts.failure_policy,
            mode: opts.mode,
            local_fallback: opts.local_fallback,
            batch_buckets,
        }
    }

    /// 构造单键分布式限流 Key：`rl:<namespace>:<dim>:<key>`。
    fn build_redis_key(&self, key_dim: &str, key: &str) -> String {
        let mut out = String::with_capacity(5 + self.namespace.len() + key_dim.len() + key.len());
        out.push_str("rl:");
        out.push_str(&self.namespace);
        out.push(':');
        out.push_str(key_dim);
        out.push(':');
        out.push_str(key);
        out
    }

    fn script_and_args(&self, cost: u64) -> (RedisScript<'static>, ScriptArgs) {
        let cost_i64 = cost.min(i64::MAX as u64) as i64;
        match (&self.algorithm, &self.behavior) {
            (
                AlgorithmSpec::TokenBucket {
                    capacity,
                    refill_rate,
                },
                RateLimitBehavior::WarmUp {
                    warm_up_secs,
                    cold_factor,
                },
            ) => (
                warm_up_script(),
                ScriptArgs::five(
                    *capacity as i64,
                    *refill_rate as i64,
                    cost_i64,
                    warm_up_secs.saturating_mul(1000) as i64,
                    *cold_factor as i64,
                ),
            ),
            (
                AlgorithmSpec::TokenBucket {
                    capacity,
                    refill_rate,
                },
                RateLimitBehavior::Queueing { max_wait_ms, .. },
            ) => (
                queue_script(),
                ScriptArgs::four(
                    *capacity as i64,
                    *refill_rate as i64,
                    cost_i64,
                    *max_wait_ms as i64,
                ),
            ),
            (
                AlgorithmSpec::TokenBucket {
                    capacity,
                    refill_rate,
                },
                RateLimitBehavior::Reject,
            ) => (
                token_bucket_script(),
                ScriptArgs::three(*capacity as i64, *refill_rate as i64, cost_i64),
            ),
            (
                AlgorithmSpec::SlidingWindow {
                    window_ms,
                    max_requests,
                },
                _,
            ) => (
                sliding_window_script(),
                ScriptArgs::three(*window_ms as i64, *max_requests as i64, cost_i64),
            ),
        }
    }

    /// 热路径同步扣减本地批量预支配额：使用线程本地缓冲组合键查表，命中路径零堆分配。
    pub(super) fn try_acquire_batch_fast(&self, key_dim: &str, key: &str, cost: u64) -> bool {
        let Some(cache) = &self.batch_buckets else {
            return false;
        };
        cache
            .get_or_init_with_buf(
                |buf| write_batch_key(buf, key_dim, key),
                || BatchQuotaBucket::new(0),
            )
            .try_take(cost)
    }

    /// 执行分布式配额获取（预留 `cost: u64`，HTTP 默认传入 `1`，后续可直接复用于 Token 限流）。
    pub(super) async fn acquire_cost(
        &self,
        template: &Limiter,
        target: RedisAcquireKey<'_>,
        cost: u64,
    ) -> RateLimitDecision {
        // 未启用全局 Redis 时已在插件构建期完成告警或报错，热路径静默直走降级策略避免日志轰炸。
        let Some(redis) = &self.redis else {
            return self.apply_failure_policy(template, &target);
        };

        let redis_key = self.build_redis_key(target.key_dim, target.key);
        let request_cost = match self.mode {
            RedisRateLimitMode::Exact => cost,
            RedisRateLimitMode::Batch { batch_size } => batch_size.max(cost),
        };
        let (script, args) = self.script_and_args(request_cost);
        match redis
            .eval_rate_limit(script, &redis_key, args.as_slice(), self.timeout)
            .await
        {
            Ok(RedisRateLimitReply::Allowed { .. }) => {
                self.top_up_batch(
                    target.key_dim,
                    target.key,
                    request_cost.saturating_sub(cost),
                );
                RateLimitDecision::Allowed
            }
            Ok(RedisRateLimitReply::Wait { wait_ms, .. }) => RateLimitDecision::Wait { wait_ms },
            Ok(RedisRateLimitReply::Denied { retry_after_ms, .. }) => RateLimitDecision::Denied {
                retry_after_ms: (retry_after_ms > 0).then_some(retry_after_ms),
            },
            Err(err) => {
                log::warn!(
                    "RateLimit [namespace={}] Redis 调用异常，执行降级策略 [{:?}]: {err}",
                    self.namespace,
                    self.failure_policy
                );
                self.apply_failure_policy(template, &target)
            }
        }
    }

    fn top_up_batch(&self, key_dim: &str, key: &str, extra: u64) {
        if extra == 0 {
            return;
        }
        if let (RedisRateLimitMode::Batch { .. }, Some(cache)) = (self.mode, &self.batch_buckets) {
            let bucket = cache.get_or_init_with_buf(
                |buf| write_batch_key(buf, key_dim, key),
                || BatchQuotaBucket::new(0),
            );
            bucket.add(extra);
        }
    }

    fn apply_failure_policy(
        &self,
        template: &Limiter,
        target: &RedisAcquireKey<'_>,
    ) -> RateLimitDecision {
        match self.failure_policy {
            RedisFailurePolicy::FailOpen => RateLimitDecision::Allowed,
            RedisFailurePolicy::FailClosed => RateLimitDecision::Denied {
                retry_after_ms: Some(1000),
            },
            RedisFailurePolicy::FallbackLocal => {
                let Some(store) = &self.local_fallback else {
                    return RateLimitDecision::Allowed;
                };
                let max_wait = match self.behavior {
                    RateLimitBehavior::Queueing { max_wait_ms, .. } => Some(max_wait_ms),
                    _ => None,
                };
                store.acquire(template, target.ip, Cow::Borrowed(target.key), max_wait)
            }
        }
    }
}
