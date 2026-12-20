use std::borrow::Cow;
use std::hash::{BuildHasher, Hash, RandomState};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use http::header::{HeaderName, RETRY_AFTER};
use mini_moka::sync::Cache;
use parking_lot::Mutex;
use pingora::proxy::Session;

use crate::context::PluginCtx;
use crate::impls::client_ip::resolve_client_ip;
use crate::impls::u64_header_value;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use galax_plugin_schema::ip_pattern::IpPattern;

mod limiter;
mod sliding_window;
mod token_bucket;

pub use galax_plugin_schema::rate_limit::*;

use limiter::{Limiter, RateLimitDecision, extract_header_key};
use sliding_window::SlidingWindowLimiter;
use token_bucket::TokenBucketLimiter;

/// 单机限流允许的最大并发 key 数（由 `mini_moka` O(1) 均摊 W-TinyLFU 自动驱逐）。
const MAX_ENTRIES: u64 = 100_000;
/// 空闲 key 的存活时长。超过该时长未活动的 key 由 `mini_moka` 自动过期回收。
const IDLE_TTL: Duration = Duration::from_secs(300);

/// 有界并发限流器缓存：热路径无锁直查 `mini_moka`，冷启动未命中时按 64 分片锁原子初始化。
///
/// # 设计原理（Why）
/// - `mini_moka::sync::Cache` 提供 O(1) 均摊 W-TinyLFU 容量驱逐与空闲过期，避免全表扫描阻塞 Worker；
/// - `mini_moka` 不提供原子 `get_with`，通过 64 分片轻量互斥锁仅保护冷启动未命中路径，
///   既避免同 key 并发首建时相互覆盖丢失计数，又保证热路径命中完全无锁。
struct BoundedLimiterCache<K> {
    cache: Cache<K, Arc<Limiter>>,
    init_locks: Box<[Mutex<()>; 64]>,
    hasher: RandomState,
}

impl<K> BoundedLimiterCache<K>
where
    K: Eq + Hash + Send + Sync + 'static,
{
    fn new(max_capacity: u64) -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(max_capacity)
                .time_to_idle(IDLE_TTL)
                .build(),
            init_locks: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            hasher: RandomState::new(),
        }
    }

    #[inline]
    fn get_or_init(&self, key: K, init: impl FnOnce() -> Limiter) -> Arc<Limiter> {
        if let Some(limiter) = self.cache.get(&key) {
            return limiter;
        }
        let shard = (self.hasher.hash_one(&key) as usize) & 63;
        let _guard = self.init_locks[shard].lock();
        if let Some(limiter) = self.cache.get(&key) {
            return limiter;
        }
        let limiter = Arc::new(init());
        self.cache.insert(key, limiter.clone());
        limiter
    }
}

impl BoundedLimiterCache<String> {
    /// 以请求头键值查询缓存，仅冷启动未命中时分配拥有型 `String`。
    ///
    /// `mini_moka` 0.10 的 `get` 要求 `Arc<K>: Borrow<Q>`，无法直接以 `&str` 查询
    /// `String` 键；这里复用线程本地临时缓冲把键写入后按 `&String` 查询，命中路径零分配。
    #[inline]
    fn get_or_init_header_key(
        &self,
        key: Cow<'_, str>,
        init: impl FnOnce() -> Limiter,
    ) -> Arc<Limiter> {
        thread_local! {
            static HEADER_KEY_BUFFER: std::cell::RefCell<String> =
                const { std::cell::RefCell::new(String::new()) };
        }
        HEADER_KEY_BUFFER.with(|buffer| {
            let mut lookup = buffer.borrow_mut();
            lookup.clear();
            lookup.push_str(key.as_ref());
            if let Some(limiter) = self.cache.get(&*lookup) {
                return limiter;
            }
            let shard = (self.hasher.hash_one(lookup.as_str()) as usize) & 63;
            let _guard = self.init_locks[shard].lock();
            if let Some(limiter) = self.cache.get(&*lookup) {
                return limiter;
            }
            let limiter = Arc::new(init());
            let owned_key = match key {
                Cow::Owned(owned) => owned,
                Cow::Borrowed(_) => lookup.clone(),
            };
            self.cache.insert(owned_key, limiter.clone());
            limiter
        })
    }
}

/// 限流模式与专属状态存储：由枚举在编译期保证不同维度互斥，且零无关容器预分配。
///
/// # 设计原理（Why）
/// - `Global` 模式直接内联单桶 `Limiter`，不分配任何并发缓存表；
/// - `KeyedIp` 仅维护栈值 `IpAddr` 缓存表与无 IP 兜底单桶，消除 `ip.to_string()` 堆分配与空字符串表；
/// - `KeyedHeader` 仅维护 `String` 缓存表；
/// - 缓存表统一采用 [`BoundedLimiterCache`]（`mini_moka` O(1) 驱逐），杜绝随机 Key 攻击阻塞 Tokio Worker。
enum RateLimitMode {
    /// `key: None`（总量限流）：所有请求共用一个内联桶，零缓存表开销。
    Global(Limiter),
    /// 按客户端 IP 维度分桶。
    KeyedIp {
        trust_x_forwarded_for: bool,
        trusted_proxies: Vec<IpPattern>,
        entries: BoundedLimiterCache<IpAddr>,
        /// 客户端 IP 无法解析时共用的兜底单桶，无需维护第二张字符串映射表。
        unknown_limiter: Limiter,
    },
    /// 按指定请求头维度分桶。
    KeyedHeader {
        name: HeaderName,
        entries: BoundedLimiterCache<String>,
    },
    /// 按预编译 CEL 风格值表达式动态提取限流 Key 分桶。
    KeyedExpr {
        expr: galax_model::ValueExpr,
        entries: BoundedLimiterCache<String>,
    },
}

struct RateLimitRuntimeConfig {
    /// 模板限流器，用于为新 key 派生配置相同、状态归零的独立实例。
    template: Limiter,
    /// 互斥限流模式与对应存储。
    mode: RateLimitMode,
    /// 被限流时返回的状态码。
    rejected_status: u16,
    /// 被限流时返回的响应体（构建期预构建为 `Bytes`，拒绝路径零拷贝）。
    rejected_message: bytes::Bytes,
}

/// 单机限流插件。
pub struct RateLimitPlugin {
    /// 当前插件代际独占的不可变运行配置与模式专属状态存储。
    runtime: RateLimitRuntimeConfig,
}

impl RateLimitPlugin {
    /// 根据算法规格构造模板限流器（参数校验统一委托 schema 层，避免双处维护）。
    #[cfg(test)]
    fn build_template(spec: &AlgorithmSpec) -> anyhow::Result<Limiter> {
        validate_algorithm_spec(spec)?;
        Ok(Self::build_template_unchecked(spec))
    }

    /// 在调用方已完成配置校验的前提下直接构造算法模板。
    fn build_template_unchecked(spec: &AlgorithmSpec) -> Limiter {
        match spec {
            AlgorithmSpec::TokenBucket {
                capacity,
                refill_rate,
            } => Limiter::TokenBucket(TokenBucketLimiter::new(*capacity, *refill_rate as f64)),
            AlgorithmSpec::SlidingWindow {
                window_ms,
                max_requests,
            } => Limiter::SlidingWindow(Box::new(SlidingWindowLimiter::new(
                Duration::from_millis(*window_ms),
                *max_requests,
            ))),
        }
    }

    /// 构建受 `MAX_ENTRIES` 与 `IDLE_TTL` 约束的有界并发限流缓存。
    fn build_bounded_cache<K>() -> BoundedLimiterCache<K>
    where
        K: Eq + Hash + Send + Sync + 'static,
    {
        BoundedLimiterCache::new(MAX_ENTRIES)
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
        HookOutput::Ready({
            let rt = &self.runtime;
            let (key_label, decision) = match &rt.mode {
                RateLimitMode::Global(limiter) => ("all", limiter.try_acquire()),
                RateLimitMode::KeyedIp {
                    trust_x_forwarded_for,
                    trusted_proxies,
                    entries,
                    unknown_limiter,
                } => {
                    let decision = if let Some(ip) =
                        resolve_client_ip(session, ctx, *trust_x_forwarded_for, trusted_proxies)
                    {
                        let limiter = entries.get_or_init(ip, || rt.template.new_instance());
                        limiter.try_acquire()
                    } else {
                        unknown_limiter.try_acquire()
                    };
                    ("ip", decision)
                }
                RateLimitMode::KeyedHeader { name, entries } => {
                    let key = extract_header_key(name, session);
                    let limiter =
                        entries.get_or_init_header_key(key, || rt.template.new_instance());
                    (name.as_str(), limiter.try_acquire())
                }
                RateLimitMode::KeyedExpr { expr, entries } => {
                    let expr_ctx =
                        crate::impls::rule_expr::SessionExprCtx::for_request(session, ctx);
                    let evaluated = galax_model::eval_value(expr, &expr_ctx);
                    let trimmed = evaluated.trim();
                    let key = if trimmed.is_empty() {
                        "__missing__"
                    } else {
                        trimmed
                    };
                    let limiter = entries
                        .get_or_init_header_key(Cow::Borrowed(key), || rt.template.new_instance());
                    ("expr", limiter.try_acquire())
                }
            };

            match decision {
                RateLimitDecision::Allowed => Ok(PluginAction::Continue),
                RateLimitDecision::Denied { retry_after_ms } => {
                    log::debug!(
                        "RateLimit 插件拦截: key 维度={} 算法={} 触发限流,建议 {} 毫秒后重试",
                        key_label,
                        rt.template.algorithm(),
                        retry_after_ms.unwrap_or(0)
                    );
                    // 构造带 Retry-After 头的短路响应
                    let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(1);
                    if let Some(ms) = retry_after_ms {
                        // Retry-After 按 HTTP 规范以秒为单位,向上取整
                        let secs = ms.div_ceil(1000);
                        if secs > 0
                            && let Some(val) = u64_header_value(secs)
                        {
                            headers.push((RETRY_AFTER, val));
                        }
                    }
                    let reason = format!(
                        "限流触发: key维度={}, 算法={}, 建议 {}ms 后重试",
                        key_label,
                        rt.template.algorithm(),
                        retry_after_ms.unwrap_or(0)
                    );
                    Ok(PluginAction::ShortCircuit {
                        status: rt.rejected_status,
                        body: rt.rejected_message.clone(),
                        headers: if headers.is_empty() {
                            None
                        } else {
                            Some(headers.into())
                        },
                        reason: Some(Cow::Owned(reason)),
                    })
                }
            }
        })
    }
}

impl GatewayPluginWithConfig for RateLimitPlugin {
    type Config = RateLimitConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        validate_rate_limit_config(&config)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        let template = Self::build_template_unchecked(&config.algorithm);
        let mode = match &config.key {
            None => RateLimitMode::Global(template.new_instance()),
            Some(spec) => match spec
                .compile()
                .map_err(|error| crate::PluginError::validation(META.name, error))?
            {
                CompiledKeySpec::Ip {
                    trust_x_forwarded_for,
                    trusted_proxies,
                } => RateLimitMode::KeyedIp {
                    trust_x_forwarded_for,
                    trusted_proxies,
                    entries: Self::build_bounded_cache(),
                    unknown_limiter: template.new_instance(),
                },
                CompiledKeySpec::Header { name } => RateLimitMode::KeyedHeader {
                    name,
                    entries: Self::build_bounded_cache(),
                },
                CompiledKeySpec::Expr { expr } => RateLimitMode::KeyedExpr {
                    expr,
                    entries: Self::build_bounded_cache(),
                },
            },
        };
        Ok(Arc::new(RateLimitPlugin {
            runtime: RateLimitRuntimeConfig {
                template,
                mode,
                rejected_status: config.rejected_status,
                rejected_message: bytes::Bytes::from(config.rejected_message),
            },
        }))
    }
}

crate::register_plugin!(RateLimitPlugin, galax_plugin_schema::rate_limit::META);

#[cfg(test)]
mod tests;
