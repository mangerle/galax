use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader,
};
use http::HeaderValue;
use http::header::RETRY_AFTER;

mod limiter;
mod sliding_window;
mod token_bucket;

use limiter::{CompiledKeySpec, KeySpec, RateLimitDecision, RateLimiter};
use sliding_window::SlidingWindowLimiter;
use token_bucket::TokenBucketLimiter;

/// 限流算法配置规格。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AlgorithmSpec {
    /// 令牌桶:以恒定速率补充令牌,允许突发,长期平均速率受限。
    TokenBucket {
        /// 桶容量,即允许积压的最大令牌数(瞬时可放行的突发请求数)。
        capacity: u32,
        /// 每秒补充的令牌数(长期平均允许的 QPS)。
        refill_rate: u32,
    },
    /// 滑动窗口:在指定时间窗口内最多允许 N 个请求,无窗口边界突刺。
    SlidingWindow {
        /// 窗口时长(毫秒)。
        window_ms: u64,
        /// 窗口内允许通过的最大请求数。
        max_requests: u32,
    },
}

/// 限流插件配置。
#[derive(Deserialize)]
pub struct RateLimitConfig {
    /// 限流算法及其参数。
    pub algorithm: AlgorithmSpec,
    /// 限流 key 维度,决定「按什么区分请求方分别计数」。
    ///
    /// 留空(默认 `None`)表示**不区分请求方**,所有命中本插件的请求共用一个桶;
    /// 此时限流的「作用范围」由插件挂载位置决定:
    /// - 挂**路由插件** → 本路由总量限流(保护单个下游服务);
    /// - 挂**全局插件** → 全网关总量限流(保护网关整体容量)。
    ///
    /// 配置为 `Ip` / `Header` 时按对应维度分别计数(防滥用 / 公平性)。
    /// key 维度与挂载位置正交,可组合,如「路由插件 + Ip」= 本路由内每 IP 限额。
    #[serde(default)]
    pub key: Option<KeySpec>,
    /// 被限流时返回的 HTTP 状态码,默认 429 Too Many Requests。
    #[serde(default = "default_rejected_status")]
    pub rejected_status: u16,
    /// 被限流时返回的响应体内容(JSON 字符串)。
    #[serde(default = "default_rejected_message")]
    pub rejected_message: String,
}

fn default_rejected_status() -> u16 {
    429
}

fn default_rejected_message() -> String {
    "{\"error\": \"Too Many Requests\", \"message\": \"请求过于频繁,请稍后再试\"}".to_string()
}

/// 单个限流条目:限流器实例 + 原子最近访问时间（相对插件创建基准的毫秒数）。
///
/// 使用 `AtomicU64` 而非可变 `Instant`，使热路径查询只需 `DashMap::get` 分片读锁即可更新
/// 活跃时间戳，避免多线程同分片请求退化为 `get_mut` 独占写锁串行化。
struct Entry {
    limiter: Arc<dyn RateLimiter>,
    last_access_ms: AtomicU64,
}

/// 单机限流允许的最大并发 key 数。超过即触发空闲清理。
const MAX_ENTRIES: usize = 100_000;
/// 空闲 key 的存活时长。超过该时长未活动的 key 在清理时被移除。
const IDLE_TTL: Duration = Duration::from_secs(300);
/// 空闲清理的最小触发间隔:超限状态下每请求全表 retain 是二次 DoS
/// (攻击者保持 >MAX_ENTRIES 活跃 key 时,retain 遍历全部分片且无清理收益),
/// 降频到 1 次/秒将开销收敛为常数级。
const EVICT_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// 单机限流插件。
///
/// 架构概述:
/// - **算法抽象**:[`RateLimiter`] trait 统一不同算法的决策接口,当前提供
///   令牌桶与滑动窗口两种实现;新增算法只需实现 trait 并在 [`AlgorithmSpec`] 增分支。
/// - **两个正交维度**:限流的「作用范围」(本路由 / 整个网关)由插件挂载位置
///   (全局插件 / 路由插件)决定;「限流粒度」(按什么区分请求方)由 `key` 配置决定。
///   二者独立,不重复表达——这是与业界主流网关(Kong/APISIX/Spring Cloud Gateway)
///   一致的设计。
/// - **key 隔离**:每个 key(如每个客户端 IP)持有独立的限流器实例,互不干扰。
///   插件持有一份「模板限流器」,新 key 首次出现时通过 `new_instance` 克隆出独立实例。
///   `key` 为 `None` 时所有请求共用 `SHARED_KEY` 单桶,即「总量限流」。
/// - **细粒度锁**:`entries` map 仅在「取/建 limiter + 更新访问时间」时短暂持锁,
///   随即 clone 出 `Arc` 释放锁;实际计数决策在锁外由 limiter 内部自锁完成,
///   不同 key 的请求互不阻塞。`Arc` 保证 limiter 在锁外决策期间存活,
///   不受 `evict_idle` 清理影响。
/// - **内存保护**:当 entry 数量超过 `MAX_ENTRIES` 时,触发懒清理,移除超过
///   `IDLE_TTL` 未活动的 key,防止恶意流量伪造大量 key 导致内存膨胀。
///
/// 设计为同步决策:单机限流是纯内存操作。未来若引入分布式限流(Redis 等),
/// 其状态存储与算法实现本质不同,应独立建模,不应强行塞入本插件。
struct RateLimitRuntimeConfig {
    /// 模板限流器,用于为新 key 克隆出配置相同、状态独立的实例。
    template: Arc<dyn RateLimiter>,
    /// 限流 key 维度。`None` 表示不区分请求方,所有请求共用一个桶。
    key_spec: Option<CompiledKeySpec>,
    /// 被限流时返回的状态码。
    rejected_status: u16,
    /// 被限流时返回的响应体(构建期预构建为 Bytes, 拒绝路径共享只读配置，零拷贝)。
    rejected_message: bytes::Bytes,
}

pub struct RateLimitPlugin {
    /// 当前插件代际独占的不可变运行配置。
    runtime: RateLimitRuntimeConfig,
    /// `key: None`（总量限流）专用单桶直连实例，热路径完全绕过 DashMap 与淘汰逻辑。
    shared_limiter: Option<Arc<dyn RateLimiter>>,
    /// 插件创建时刻基准（用于将单调时间戳编码为 `AtomicU64` 毫秒）。
    created_at: Instant,
    /// key → 限流条目并发分片映射 (DashMap)。热路径通过 `get()` 分片读锁访问。
    entries: DashMap<String, Entry>,
    /// IP 限流专用栈值键映射（避免每请求 `ip.to_string()` 堆分配）。
    ip_entries: DashMap<IpAddr, Entry>,
    /// 近似条目计数器：消除热路径每请求调用 `DashMap::len()` 扫描全部 shard 读锁的严重瓶颈。
    entry_count: AtomicUsize,
    /// 上次空闲清理的时刻(驱逐降频用,见 [`Self::evict_idle`])。
    last_evict: parking_lot::Mutex<Option<Instant>>,
}

impl RateLimitPlugin {
    /// 根据算法规格构造模板限流器,同时完成参数合法性校验。
    fn build_template(spec: &AlgorithmSpec) -> anyhow::Result<Arc<dyn RateLimiter>> {
        match spec {
            AlgorithmSpec::TokenBucket {
                capacity,
                refill_rate,
            } => {
                if *capacity == 0 {
                    anyhow::bail!("令牌桶 capacity 必须大于 0");
                }
                if *refill_rate == 0 {
                    anyhow::bail!("令牌桶 refill_rate 必须大于 0");
                }
                Ok(Arc::new(TokenBucketLimiter::new(
                    *capacity,
                    *refill_rate as f64,
                )))
            }
            AlgorithmSpec::SlidingWindow {
                window_ms,
                max_requests,
            } => {
                if *window_ms == 0 {
                    anyhow::bail!("滑动窗口 window_ms 必须大于 0");
                }
                if *max_requests == 0 {
                    anyhow::bail!("滑动窗口 max_requests 必须大于 0");
                }
                Ok(Arc::new(SlidingWindowLimiter::new(
                    Duration::from_millis(*window_ms),
                    *max_requests,
                )))
            }
        }
    }

    /// 懒清理:移除超过 `IDLE_TTL` 未活动的 entry。
    ///
    /// 仅在 entry 数量超过 `MAX_ENTRIES` 时触发,平时零开销;超限状态下
    /// 降频到 [`EVICT_MIN_INTERVAL`] 一次——若每请求都执行,攻击者只需保持
    /// 超过 `MAX_ENTRIES` 的活跃 key,就能让每个请求触发全表 retain(遍历全部
    /// 分片且无清理收益)与日志刷屏,在被限流保护的路径上叠加第二次 DoS。
    #[inline]
    fn elapsed_ms(&self, ts: Instant) -> u64 {
        u64::try_from(ts.saturating_duration_since(self.created_at).as_millis()).unwrap_or(u64::MAX)
    }

    fn evict_idle(&self, now: Instant) {
        // 非阻塞 try_lock: 已有并发线程正在执行驱逐时当前请求立即放行，消除请求线程阻塞排队。
        let Some(mut last) = self.last_evict.try_lock() else {
            return;
        };
        if last.is_some_and(|t| now.saturating_duration_since(t) < EVICT_MIN_INTERVAL) {
            return;
        }
        *last = Some(now);
        drop(last);

        let now_ms = self.elapsed_ms(now);
        let ttl_ms = u64::try_from(IDLE_TTL.as_millis()).unwrap_or(u64::MAX);
        // 启动/创建不足 IDLE_TTL 时尚无条目可能超期，直接跳过避免误清全部桶
        if let Some(cutoff_ms) = now_ms.checked_sub(ttl_ms) {
            let before = self.entries.len() + self.ip_entries.len();
            self.entries
                .retain(|_, entry| entry.last_access_ms.load(Ordering::Relaxed) > cutoff_ms);
            self.ip_entries
                .retain(|_, entry| entry.last_access_ms.load(Ordering::Relaxed) > cutoff_ms);
            let after = self.entries.len() + self.ip_entries.len();
            self.entry_count.store(after, Ordering::Relaxed);
            if before != after {
                log::info!(
                    "限流插件 DashMap 触发空闲清理:清理前 {} 个,清理后 {} 个",
                    before,
                    after
                );
            } else {
                log::debug!(
                    "限流插件 DashMap 空闲清理无过期条目(当前 {} 个,超过上限 {}),保持现状",
                    after,
                    MAX_ENTRIES
                );
            }
            if after > MAX_ENTRIES {
                self.evict_lru();
            }
        } else {
            let current = self.entries.len() + self.ip_entries.len();
            self.entry_count.store(current, Ordering::Relaxed);
            if current > MAX_ENTRIES {
                self.evict_lru();
            }
        }
    }

    /// 栈上定长采样近似 LRU 淘汰：通过 512 槽栈上数组估计分位淘汰阈值，
    /// 彻底消灭每轮分配 10 万条 `Vec<u64>`（~800KB）的大内存抖动，再分小批截断超出部分。
    fn evict_lru_map<K: Eq + std::hash::Hash + Clone>(map: &DashMap<K, Entry>) {
        const SAMPLE_CAP: usize = 512;
        const BATCH_CAP: usize = 256;

        let total = map.len();
        let excess = total.saturating_sub(MAX_ENTRIES);
        if excess == 0 {
            return;
        }
        let mut samples = [0u64; SAMPLE_CAP];
        let mut sample_len = 0usize;
        let stride = (total / SAMPLE_CAP).max(1);
        for (idx, entry) in map.iter().enumerate() {
            if idx % stride == 0 {
                samples[sample_len] = entry.value().last_access_ms.load(Ordering::Relaxed);
                sample_len += 1;
                if sample_len == SAMPLE_CAP {
                    break;
                }
            }
        }
        if sample_len > 0 {
            let evict_idx = ((excess as f64 / total as f64) * sample_len as f64)
                .ceil()
                .max(1.0) as usize;
            let pivot = evict_idx.min(sample_len) - 1;
            let (_, nth, _) = samples[..sample_len].select_nth_unstable(pivot);
            let cutoff = *nth;
            map.retain(|_, entry| entry.last_access_ms.load(Ordering::Relaxed) >= cutoff);
        }

        // 若大量同毫秒时间戳打平导致残留仍超限，分小批定量截断（单次 Vec 上限 256 个 key）
        let mut batch_keys: Vec<K> = Vec::with_capacity(BATCH_CAP);
        while map.len() > MAX_ENTRIES {
            let need = (map.len() - MAX_ENTRIES).min(BATCH_CAP);
            batch_keys.clear();
            batch_keys.extend(map.iter().take(need).map(|e| e.key().clone()));
            if batch_keys.is_empty() {
                break;
            }
            for k in &batch_keys {
                map.remove(k);
            }
        }
    }

    fn evict_lru(&self) {
        let before = self.entries.len() + self.ip_entries.len();
        Self::evict_lru_map(&self.entries);
        Self::evict_lru_map(&self.ip_entries);
        let final_len = self.entries.len() + self.ip_entries.len();
        self.entry_count.store(final_len, Ordering::Relaxed);
        log::info!(
            "限流插件 DashMap 触发 LRU 硬淘汰:淘汰 {} 个 key,当前 {} 个",
            before.saturating_sub(final_len),
            final_len
        );
    }
}
impl GatewayPlugin for RateLimitPlugin {
    fn name(&self) -> &'static str {
        "RateLimit"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let rt = &self.runtime;
            // 快路径：总量限流（key: None）直连单桶，零 DashMap 锁与时钟开销
            let (key_label, decision) = if let Some(ref shared) = self.shared_limiter {
                ("all", shared.try_acquire())
            } else {
                let spec = rt
                    .key_spec
                    .as_ref()
                    .expect("非总量限流模式必定持有 key_spec");
                let key_label = spec.label();
                let now = Instant::now();
                let now_ms = self.elapsed_ms(now);

                if self.entry_count.load(Ordering::Relaxed) > MAX_ENTRIES {
                    self.evict_idle(now);
                }

                // IP 模式快路径：直接以栈值 `IpAddr` 查表，零 `ip.to_string()` 堆分配
                let limiter = if let CompiledKeySpec::Ip {
                    trust_x_forwarded_for,
                } = spec
                    && let Some(ip) =
                        crate::impls::client_ip::resolve_client_ip(session, *trust_x_forwarded_for)
                {
                    if let Some(entry) = self.ip_entries.get(&ip) {
                        entry.last_access_ms.store(now_ms, Ordering::Relaxed);
                        entry.limiter.clone()
                    } else {
                        let entry = self.ip_entries.entry(ip).or_insert_with(|| {
                            self.entry_count.fetch_add(1, Ordering::Relaxed);
                            Entry {
                                limiter: rt.template.new_instance(),
                                last_access_ms: AtomicU64::new(now_ms),
                            }
                        });
                        entry.last_access_ms.store(now_ms, Ordering::Relaxed);
                        entry.limiter.clone()
                    }
                } else {
                    let key: Cow<'_, str> = spec.extract(session);
                    // 命中已有 key 仅使用 DashMap::get 分片共享读锁 + AtomicU64 更新活跃时间
                    if let Some(entry) = self.entries.get(key.as_ref()) {
                        entry.last_access_ms.store(now_ms, Ordering::Relaxed);
                        entry.limiter.clone()
                    } else {
                        let entry = self.entries.entry(key.into_owned()).or_insert_with(|| {
                            self.entry_count.fetch_add(1, Ordering::Relaxed);
                            Entry {
                                limiter: rt.template.new_instance(),
                                last_access_ms: AtomicU64::new(now_ms),
                            }
                        });
                        entry.last_access_ms.store(now_ms, Ordering::Relaxed);
                        entry.limiter.clone()
                    }
                };
                (key_label, limiter.try_acquire())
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

fn validate_rate_limit_config(config: &RateLimitConfig) -> anyhow::Result<()> {
    if !(300..600).contains(&config.rejected_status) {
        anyhow::bail!(
            "限流插件配置无效: rejected_status({}) 必须在 300..=599 范围内,\
             2xx 会被客户端当作成功、1xx 无响应体语义",
            config.rejected_status
        );
    }
    if let Some(key) = &config.key {
        let _ = key.compile()?;
    }
    match &config.algorithm {
        AlgorithmSpec::TokenBucket {
            capacity,
            refill_rate,
        } => {
            if *capacity == 0 {
                anyhow::bail!("令牌桶 capacity 必须大于 0");
            }
            if *refill_rate == 0 {
                anyhow::bail!("令牌桶 refill_rate 必须大于 0");
            }
        }
        AlgorithmSpec::SlidingWindow {
            window_ms,
            max_requests,
        } => {
            if *window_ms == 0 {
                anyhow::bail!("滑动窗口 window_ms 必须大于 0");
            }
            if *max_requests == 0 {
                anyhow::bail!("滑动窗口 max_requests 必须大于 0");
            }
        }
    }
    Ok(())
}

impl GatewayPluginWithConfig for RateLimitPlugin {
    type Config = RateLimitConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        validate_rate_limit_config(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        validate_rate_limit_config(&config)?;
        let template = Self::build_template(&config.algorithm)?;
        let key_spec = match &config.key {
            Some(spec) => Some(spec.compile()?),
            None => None,
        };
        let shared_limiter = if key_spec.is_none() {
            Some(template.new_instance())
        } else {
            None
        };
        Ok(Arc::new(RateLimitPlugin {
            runtime: RateLimitRuntimeConfig {
                template,
                key_spec,
                rejected_status: config.rejected_status,
                rejected_message: bytes::Bytes::from(config.rejected_message),
            },
            shared_limiter,
            created_at: Instant::now(),
            entries: DashMap::new(),
            ip_entries: DashMap::new(),
            entry_count: AtomicUsize::new(0),
            last_evict: parking_lot::Mutex::new(None),
        }))
    }
}

/// 在栈上将正整数编码为 `HeaderValue`，避免 `Retry-After` 拒绝路径的堆 `String` 分配。
#[inline]
fn u64_header_value(mut n: u64) -> Option<HeaderValue> {
    let mut buf = [0u8; 20];
    let mut idx = buf.len();
    loop {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    HeaderValue::from_bytes(&buf[idx..]).ok()
}

crate::register_plugin!(
    RateLimitPlugin,
    "RateLimit",
    "限流保护 (RateLimit)",
    "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
    "traffic"
);

#[cfg(test)]
mod tests;
