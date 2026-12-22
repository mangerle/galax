//! 限流插件（统一支持单机内存与 Redis 分布式集群协同、令牌桶 / 滑动窗口 / 预热 / 有界匀速排队）。

use std::borrow::Cow;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use galax_common::bounded_cache::ShardedBoundedCache;
use http::header::{HeaderName, RETRY_AFTER};
use pingora::proxy::Session;

use crate::context::PluginCtx;
use crate::impls::client_ip::resolve_client_ip;
use crate::impls::u64_header_value;
use crate::runtime::PluginBuildContext;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use galax_plugin_schema::ip_pattern::IpPattern;

mod limiter;
mod queue;
mod redis_limiter;
mod sliding_window;
mod token_bucket;
mod warm_up;

pub use galax_plugin_schema::rate_limit::*;

use limiter::{Limiter, RateLimitDecision, extract_header_key, fold_long_key};
use queue::QueueLimiterState;
use redis_limiter::{RedisAcquireKey, RedisRateLimitBackend, RedisRateLimitOptions};
use sliding_window::SlidingWindowLimiter;
use token_bucket::TokenBucketLimiter;
use warm_up::WarmUpTokenBucketLimiter;

/// 单机限流允许的最大并发 key 数（由 `ShardedBoundedCache` 底层 W-TinyLFU 自动驱逐）。
const MAX_ENTRIES: u64 = 100_000;
/// 空闲 key 的存活时长。超过该时长未活动的 key 由底层缓存自动过期回收。
const IDLE_TTL: Duration = Duration::from_secs(300);

/// 纯无状态限流 Key 提取器（与底层计数存储正交解耦，避免 Redis 模式下冗余分配本地缓存表）。
enum KeyExtractor {
    /// `key: None`（总量限流）：所有请求共用单一配额桶。
    All,
    /// 按客户端 IP 维度提取。
    Ip {
        trust_x_forwarded_for: bool,
        trusted_proxies: Vec<IpPattern>,
    },
    /// 按指定请求头维度提取。
    Header { name: HeaderName },
    /// 按预编译 CEL 风格值表达式动态提取。
    Expr { expr: galax_model::ValueExpr },
}

/// 单机内存计数存储（仅在 `storage: local` 或 `storage: redis` + `FallbackLocal` 时按需构建）。
enum LocalLimiterStore {
    /// 总量模式内联单桶，零缓存表开销。
    Global(Limiter),
    /// 客户端 IP 维度：栈值 `IpAddr` 表 + 无 IP 兜底单桶。
    KeyedIp {
        entries: ShardedBoundedCache<IpAddr, Limiter>,
        unknown_limiter: Limiter,
    },
    /// 请求头或动态表达式维度：有界字符串键缓存表。
    KeyedStr {
        entries: ShardedBoundedCache<String, Limiter>,
    },
}

impl LocalLimiterStore {
    fn from_extractor(extractor: &KeyExtractor, template: &Limiter) -> Self {
        match extractor {
            KeyExtractor::All => Self::Global(template.new_instance()),
            KeyExtractor::Ip { .. } => Self::KeyedIp {
                entries: build_bounded_cache(),
                unknown_limiter: template.new_instance(),
            },
            KeyExtractor::Header { .. } | KeyExtractor::Expr { .. } => Self::KeyedStr {
                entries: build_bounded_cache(),
            },
        }
    }

    fn acquire(
        &self,
        template: &Limiter,
        ip: Option<IpAddr>,
        str_key: Cow<'_, str>,
        max_wait_ms: Option<u64>,
    ) -> RateLimitDecision {
        let run = |limiter: &Limiter| match max_wait_ms {
            Some(ms) => limiter.try_acquire_queued(ms),
            None => limiter.try_acquire(),
        };
        match self {
            Self::Global(limiter) => run(limiter),
            Self::KeyedIp {
                entries,
                unknown_limiter,
            } => {
                if let Some(addr) = ip {
                    let limiter = entries.get_or_init(addr, || template.new_instance());
                    run(&limiter)
                } else {
                    run(unknown_limiter)
                }
            }
            Self::KeyedStr { entries } => {
                let limiter = entries.get_or_init_str(str_key, || template.new_instance());
                run(&limiter)
            }
        }
    }
}

enum StorageRuntime {
    Local(LocalLimiterStore),
    Redis(RedisRateLimitBackend),
}

struct ExtractedKey<'s> {
    dim: &'s str,
    ip: Option<IpAddr>,
    str_key: Cow<'s, str>,
}

impl KeyExtractor {
    fn from_key_spec(spec: Option<&KeySpec>) -> crate::PluginResult<Self> {
        let Some(spec) = spec else {
            return Ok(Self::All);
        };
        let compiled = spec
            .compile()
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(match compiled {
            CompiledKeySpec::Ip {
                trust_x_forwarded_for,
                trusted_proxies,
            } => Self::Ip {
                trust_x_forwarded_for,
                trusted_proxies,
            },
            CompiledKeySpec::Header { name } => Self::Header { name },
            CompiledKeySpec::Expr { expr } => Self::Expr { expr },
        })
    }

    /// 提取统一限流键：`Header` 维度保留实际小写请求头名（如 `x-user-id`），防止同 `namespace` 跨头碰撞。
    fn extract<'a, 's>(
        &'a self,
        session: &'s Session,
        ctx: &PluginCtx,
        need_ip_str: bool,
    ) -> ExtractedKey<'s>
    where
        'a: 's,
    {
        match self {
            Self::All => ExtractedKey {
                dim: "all",
                ip: None,
                str_key: Cow::Borrowed("all"),
            },
            Self::Ip {
                trust_x_forwarded_for,
                trusted_proxies,
            } => {
                let ip = resolve_client_ip(session, ctx, *trust_x_forwarded_for, trusted_proxies);
                let str_key = if need_ip_str {
                    ip.map(|addr| Cow::Owned(addr.to_string()))
                        .unwrap_or(Cow::Borrowed("unknown"))
                } else {
                    Cow::Borrowed("")
                };
                ExtractedKey {
                    dim: "ip",
                    ip,
                    str_key,
                }
            }
            Self::Header { name } => ExtractedKey {
                dim: name.as_str(),
                ip: None,
                str_key: extract_header_key(name, session),
            },
            Self::Expr { expr } => {
                let expr_ctx = crate::impls::rule_expr::SessionExprCtx::for_request(session, ctx);
                let evaluated = galax_model::eval_value(expr, &expr_ctx);
                let trimmed = evaluated.trim();
                let str_key = if trimmed.is_empty() {
                    Cow::Borrowed("__missing__")
                } else {
                    Cow::Owned(fold_long_key(trimmed).into_owned())
                };
                ExtractedKey {
                    dim: "expr",
                    ip: None,
                    str_key,
                }
            }
        }
    }
}

struct RateLimitRuntimeConfig {
    /// 模板限流器，用于为新 key 派生配置相同、状态归零的独立实例。
    template: Limiter,
    /// 正交的 Key 提取策略（不携带任何状态容器）。
    extractor: KeyExtractor,
    /// 计数存储后端（单机或 Redis）。
    storage: StorageRuntime,
    /// 匀速排队并发等待状态（仅 `behavior: queueing` 时初始化）。
    queue_state: Option<QueueLimiterState>,
    /// 被限流时返回的状态码。
    rejected_status: u16,
    /// 被限流时返回的响应体（构建期预构建为 `Bytes`，拒绝路径零拷贝）。
    rejected_message: bytes::Bytes,
}

/// 限流插件（支持单机内存与 Redis 分布式集群协同）。
pub struct RateLimitPlugin {
    /// 当前插件代际独占的不可变运行配置与存储后端。
    runtime: RateLimitRuntimeConfig,
}

fn build_bounded_cache<K>() -> ShardedBoundedCache<K, Limiter>
where
    K: Eq + Hash + Send + Sync + 'static,
{
    ShardedBoundedCache::new(MAX_ENTRIES, IDLE_TTL)
}

impl RateLimitPlugin {
    /// 根据算法规格构造模板限流器（参数校验统一委托 schema 层，避免双处维护）。
    #[cfg(test)]
    fn build_template(spec: &AlgorithmSpec) -> anyhow::Result<Limiter> {
        validate_algorithm_spec(spec)?;
        Ok(Self::build_template_unchecked(
            spec,
            &RateLimitBehavior::Reject,
        ))
    }

    /// 在调用方已完成配置校验的前提下直接构造算法模板。
    fn build_template_unchecked(spec: &AlgorithmSpec, behavior: &RateLimitBehavior) -> Limiter {
        match (spec, behavior) {
            (
                AlgorithmSpec::TokenBucket {
                    capacity,
                    refill_rate,
                },
                RateLimitBehavior::WarmUp {
                    warm_up_secs,
                    cold_factor,
                },
            ) => Limiter::WarmUp(Box::new(WarmUpTokenBucketLimiter::new(
                *capacity,
                *refill_rate,
                *warm_up_secs,
                *cold_factor,
            ))),
            (
                AlgorithmSpec::TokenBucket {
                    capacity,
                    refill_rate,
                },
                _,
            ) => Limiter::TokenBucket(TokenBucketLimiter::new(*capacity, *refill_rate as f64)),
            (
                AlgorithmSpec::SlidingWindow {
                    window_ms,
                    max_requests,
                },
                _,
            ) => Limiter::SlidingWindow(Box::new(SlidingWindowLimiter::new(
                Duration::from_millis(*window_ms),
                *max_requests,
            ))),
        }
    }

    fn build_denied_action(
        rt: &RateLimitRuntimeConfig,
        key_label: &str,
        retry_after_ms: Option<u64>,
    ) -> PluginAction {
        log::debug!(
            "RateLimit 插件拦截: key 维度={} 算法={} 触发限流,建议 {} 毫秒后重试",
            key_label,
            rt.template.algorithm(),
            retry_after_ms.unwrap_or(0)
        );
        let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(1);
        if let Some(ms) = retry_after_ms {
            let secs = ms.div_ceil(1000);
            if secs > 0
                && let Some(val) = u64_header_value(secs)
            {
                headers.push((RETRY_AFTER, val));
            }
        }
        PluginAction::ShortCircuit {
            status: rt.rejected_status,
            body: rt.rejected_message.clone(),
            headers: if headers.is_empty() {
                None
            } else {
                Some(headers.into())
            },
            reason: Some(Cow::Borrowed("触发限流拦截")),
        }
    }
}

impl GatewayPlugin for RateLimitPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let rt = &self.runtime;
        match &rt.storage {
            StorageRuntime::Redis(redis_backend) => {
                let extracted = rt.extractor.extract(session, ctx, true);
                // Queueing + Redis 模式必须在请求 Redis 预留全局 tat 槽位之前先原子抢占本地等待名额，
                // 否则瞬时洪峰穿透预检后会白白推进 Redis 全局 tat 再于本地被 429 拒绝。
                let wait_guard = if let Some(queue) = &rt.queue_state {
                    let Some(guard) = queue.try_acquire_slot() else {
                        log::debug!(
                            "RateLimit 并发等待数已达上限 [max_waiting={}]，触发快速失败（跳过 Redis 预留）",
                            queue.max_waiting
                        );
                        return HookOutput::Ready(Ok(Self::build_denied_action(
                            rt,
                            extracted.dim,
                            Some(100),
                        )));
                    };
                    Some(guard)
                } else {
                    None
                };
                if redis_backend.try_acquire_batch_fast(
                    extracted.dim,
                    extracted.str_key.as_ref(),
                    1,
                ) {
                    drop(wait_guard);
                    return HookOutput::Ready(Ok(PluginAction::Continue));
                }
                let dim = extracted.dim;
                let ip = extracted.ip;
                let owned_key = extracted.str_key.into_owned();
                HookOutput::Pending(Box::pin(async move {
                    let decision = redis_backend
                        .acquire_cost(
                            &rt.template,
                            RedisAcquireKey {
                                key_dim: dim,
                                key: &owned_key,
                                ip,
                            },
                            1,
                        )
                        .await;
                    Ok(match decision {
                        RateLimitDecision::Allowed => {
                            drop(wait_guard);
                            PluginAction::Continue
                        }
                        RateLimitDecision::Wait { wait_ms } => {
                            if wait_guard.is_some() {
                                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            }
                            drop(wait_guard);
                            PluginAction::Continue
                        }
                        RateLimitDecision::Denied { retry_after_ms } => {
                            drop(wait_guard);
                            Self::build_denied_action(rt, dim, retry_after_ms)
                        }
                    })
                }))
            }
            StorageRuntime::Local(local_store) => {
                let extracted = rt.extractor.extract(session, ctx, false);
                let max_wait = rt.queue_state.as_ref().map(|q| q.max_wait_ms);
                let decision =
                    local_store.acquire(&rt.template, extracted.ip, extracted.str_key, max_wait);
                match decision {
                    RateLimitDecision::Allowed => HookOutput::Ready(Ok(PluginAction::Continue)),
                    RateLimitDecision::Denied { retry_after_ms } => HookOutput::Ready(Ok(
                        Self::build_denied_action(rt, extracted.dim, retry_after_ms),
                    )),
                    RateLimitDecision::Wait { wait_ms } => {
                        let Some(queue) = &rt.queue_state else {
                            return HookOutput::Ready(Ok(PluginAction::Continue));
                        };
                        let Some(wait_guard) = queue.try_acquire_slot() else {
                            log::debug!(
                                "RateLimit 并发等待数已达上限 [max_waiting={}]，触发快速失败",
                                queue.max_waiting
                            );
                            return HookOutput::Ready(Ok(Self::build_denied_action(
                                rt,
                                extracted.dim,
                                Some(wait_ms),
                            )));
                        };
                        HookOutput::Pending(Box::pin(async move {
                            let _guard = wait_guard;
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            Ok(PluginAction::Continue)
                        }))
                    }
                }
            }
        }
    }
}

impl GatewayPluginWithConfig for RateLimitPlugin {
    type Config = RateLimitConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        validate_rate_limit_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        let template = Self::build_template_unchecked(&config.algorithm, &config.behavior);
        let queue_state = match config.behavior {
            RateLimitBehavior::Queueing {
                max_wait_ms,
                max_waiting,
            } => Some(QueueLimiterState::new(max_wait_ms, max_waiting)),
            _ => None,
        };
        let extractor = KeyExtractor::from_key_spec(config.key.as_ref())?;
        let storage = match config.storage {
            RateLimitStorage::Local => {
                StorageRuntime::Local(LocalLimiterStore::from_extractor(&extractor, &template))
            }
            RateLimitStorage::Redis {
                namespace,
                timeout_ms,
                failure_policy,
                mode: redis_mode,
            } => {
                let redis = context.redis();
                if redis.is_none() {
                    if failure_policy == RedisFailurePolicy::FailClosed {
                        return Err(crate::PluginError::validation(
                            META.name,
                            anyhow::anyhow!(
                                "RateLimit [namespace={namespace}] 配置为 Redis FailClosed 模式，但网关未启用 Redis 连接池"
                            ),
                        ));
                    }
                    log::warn!(
                        "RateLimit [namespace={namespace}] 配置为 Redis 模式但网关未启用 Redis 连接池，运行期将按 [{failure_policy:?}] 降级（构建期仅告警一次）"
                    );
                }
                let local_fallback = (failure_policy == RedisFailurePolicy::FallbackLocal)
                    .then(|| LocalLimiterStore::from_extractor(&extractor, &template));
                StorageRuntime::Redis(RedisRateLimitBackend::new(RedisRateLimitOptions {
                    redis,
                    namespace,
                    algorithm: config.algorithm,
                    behavior: config.behavior,
                    timeout_ms,
                    failure_policy,
                    mode: redis_mode,
                    local_fallback,
                    max_entries: MAX_ENTRIES,
                    idle_ttl: IDLE_TTL,
                }))
            }
        };
        Ok(Arc::new(RateLimitPlugin {
            runtime: RateLimitRuntimeConfig {
                template,
                extractor,
                storage,
                queue_state,
                rejected_status: config.rejected_status,
                rejected_message: bytes::Bytes::from(config.rejected_message),
            },
        }))
    }
}

crate::register_plugin!(RateLimitPlugin, META);

#[cfg(test)]
mod tests;
