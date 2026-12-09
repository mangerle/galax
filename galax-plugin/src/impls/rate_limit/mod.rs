use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;

use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};

mod limiter;
mod sliding_window;
mod token_bucket;

use limiter::{KeySpec, RateLimitDecision, RateLimiter};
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

/// 不区分请求方(`key` 为 `None`)时使用的固定 key,所有命中本插件的请求共用一个桶。
const SHARED_KEY: &str = "_all_";

/// 单个限流条目:限流器实例 + 最近访问时间(用于空闲清理)。
struct Entry {
    limiter: Arc<dyn RateLimiter>,
    last_access: Instant,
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
    /// 限流算法规格（用于热更新判定算法类型是否变更）。
    algorithm_spec: AlgorithmSpec,
    /// 限流 key 维度。`None` 表示不区分请求方,所有请求共用一个桶。
    key_spec: Option<KeySpec>,
    /// 被限流时返回的状态码。
    rejected_status: u16,
    /// 被限流时返回的响应体(构建期预构建为 Bytes, 拒绝路径共享只读配置，零拷贝)。
    rejected_message: bytes::Bytes,
}

pub struct RateLimitPlugin {
    /// 可热更新的运行时配置快照。
    runtime: ArcSwap<RateLimitRuntimeConfig>,
    /// key → 限流条目并发分片映射 (DashMap)。实现零全局写锁的高并发查找与分片隔离。
    entries: DashMap<String, Entry>,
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
    fn evict_idle(&self, now: Instant) {
        {
            // 降频闸门:未到最小间隔直接跳过。last_evict 仅存 Instant 且单调
            // 递增(每次写入均为当前时刻),duration_since 不会下溢。
            let mut last = self.last_evict.lock();
            if last.is_some_and(|t| now.saturating_duration_since(t) < EVICT_MIN_INTERVAL) {
                return;
            }
            *last = Some(now);
        }
        // checked_sub:Instant 无符号,启动不足 IDLE_TTL 时 `now - IDLE_TTL` 会 panic。
        // 此时尚无 entry 能超过 TTL,直接跳过本次清理(等价于不过滤)。
        // 注意不能用 now 作 cutoff:last_access > now 恒为 false,会把全部限流桶
        // 清空,攻击者获得新满桶重新开始。
        let Some(cutoff) = now.checked_sub(IDLE_TTL) else {
            return;
        };
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.last_access > cutoff);
        let after = self.entries.len();
        self.entry_count.store(after, Ordering::Relaxed);
        if before != after {
            log::info!(
                "限流插件 DashMap 触发空闲清理:清理前 {} 个,清理后 {} 个",
                before,
                after
            );
        } else {
            // 无过期条目(攻击者保持活跃 key 的常态):info 会按请求频率刷屏,降为 debug
            log::debug!(
                "限流插件 DashMap 空闲清理无过期条目(当前 {} 个,超过上限 {}),保持现状",
                after,
                MAX_ENTRIES
            );
        }

        // 空闲清理未把表压回上限(持续轮换 key 时每条都"新鲜",retain 无收益):
        // 硬性 LRU 淘汰超出部分,让 MAX_ENTRIES 成为真正的内存硬上限。见
        // [`Self::evict_lru`]。
        if self.entries.len() > MAX_ENTRIES {
            self.evict_lru();
        }
    }

    /// 超出硬上限时按最近访问时间淘汰最旧的 key(不论是否空闲),把表压回
    /// `MAX_ENTRIES`。仅当空闲清理无效时触发;调用点已由 `evict_idle` 的
    /// 闸门降频到 1 次/秒,且每轮淘汰掉「超出部分」,稳态恒 ≤ MAX_ENTRIES +
    /// 周期内新增 key(与轮换速率无关,不再涨到 IDLE_TTL × key 轮换率)。
    ///
    /// 不淘汰「最近活跃」的 key:合法客户端/被攻击账号持续产生新访问,
    /// last_access 保持新鲜,不会成为淘汰目标;被淘汰的是轮换攻击者留下的
    /// 最久闲置 key(与 console 登录限流器的 LRU 淘汰原则一致)。
    fn evict_lru(&self) {
        let total = self.entries.len();
        let excess = total.saturating_sub(MAX_ENTRIES);
        if excess == 0 {
            self.entry_count.store(total, Ordering::Relaxed);
            return;
        }
        // 第一遍仅收集栈值 Instant（零 String 堆分配），定位第 excess 久远的截止时间
        let mut times: Vec<Instant> = Vec::with_capacity(total);
        times.extend(self.entries.iter().map(|e| e.value().last_access));
        let evict_count = excess.min(times.len());
        if evict_count == 0 {
            return;
        }
        let (_, nth, _) = times.select_nth_unstable(evict_count - 1);
        let cutoff = *nth;

        // 第二遍先清理严格早于 cutoff 的条目（零 key 克隆）
        self.entries.retain(|_, entry| entry.last_access >= cutoff);

        // 若大量条目具有完全相同的 Instant 导致仍超上限，仅克隆少量 tie key 精准补删
        let remaining = self.entries.len();
        if remaining > MAX_ENTRIES {
            let need_more = remaining - MAX_ENTRIES;
            let tie_keys: Vec<String> = self
                .entries
                .iter()
                .filter(|e| e.value().last_access == cutoff)
                .take(need_more)
                .map(|e| e.key().clone())
                .collect();
            for k in tie_keys {
                self.entries.remove(&k);
            }
        }
        let final_len = self.entries.len();
        self.entry_count.store(final_len, Ordering::Relaxed);
        log::info!(
            "限流插件 DashMap 触发 LRU 硬淘汰:淘汰 {} 个 key(超上限 {} 个),当前 {} 个",
            total.saturating_sub(final_len),
            excess,
            final_len
        );
    }
}
impl GatewayPlugin for RateLimitPlugin {
    fn name(&self) -> &str {
        "RateLimit"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn try_reconfigure(&self, args: Option<&serde_json::Value>) -> crate::PluginResult<bool> {
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        let cfg: RateLimitConfig = serde_json::from_value(val)?;
        validate_rate_limit_config(&cfg)?;
        let cur = self.runtime.load();
        let same_family = matches!(
            (&cur.algorithm_spec, &cfg.algorithm),
            (
                AlgorithmSpec::TokenBucket { .. },
                AlgorithmSpec::TokenBucket { .. }
            ) | (
                AlgorithmSpec::SlidingWindow { .. },
                AlgorithmSpec::SlidingWindow { .. }
            )
        );
        if cur.key_spec != cfg.key || !same_family {
            return Ok(false);
        }
        // O(1) 原位更新共享参数，所有已存在活跃 key 立即按新阈值限流且保留当前状态
        if !cur.template.reconfigure(&cfg.algorithm) {
            return Ok(false);
        }
        self.runtime.store(Arc::new(RateLimitRuntimeConfig {
            template: cur.template.clone(),
            algorithm_spec: cfg.algorithm,
            key_spec: cfg.key,
            rejected_status: cfg.rejected_status,
            rejected_message: bytes::Bytes::from(cfg.rejected_message),
        }));
        Ok(true)
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let rt = self.runtime.load();
            // 提取限流 key 与可读标签。key 为 None 时所有请求共用 SHARED_KEY 单桶。
            let (key, key_label): (Cow<'_, str>, &str) = match &rt.key_spec {
                None => (Cow::Borrowed(SHARED_KEY), "all"), // 零堆分配，共用静态字符串
                Some(spec) => (spec.extract(session), spec.label()),
            };
            let now = Instant::now();

            if self.entry_count.load(Ordering::Relaxed) > MAX_ENTRIES {
                self.evict_idle(now);
            }

            // 使用 DashMap 分片互斥读写锁获取/插入 Entry，不同 Shard 互不阻塞。
            let limiter = if let Some(mut entry) = self.entries.get_mut(key.as_ref()) {
                entry.last_access = now;
                entry.limiter.clone()
            } else {
                let mut entry = self.entries.entry(key.into_owned()).or_insert_with(|| {
                    self.entry_count.fetch_add(1, Ordering::Relaxed);
                    Entry {
                        limiter: rt.template.new_instance(),
                        last_access: now,
                    }
                });
                entry.last_access = now;
                entry.limiter.clone()
            };

            let decision = limiter.try_acquire();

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
                    let mut headers = Vec::new();
                    if let Some(ms) = retry_after_ms {
                        // Retry-After 按 HTTP 规范以秒为单位,向上取整
                        let secs = ((ms as f64) / 1000.0).ceil() as u64;
                        if secs > 0 {
                            headers.push(("Retry-After".to_string(), secs.to_string()));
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
                            Some(headers)
                        },
                        reason: Some(reason),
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
    if let Some(KeySpec::Header { name }) = &config.key {
        http::header::HeaderName::from_str(name).map_err(|e| {
            anyhow::anyhow!(
                "限流 key.header.name [{}] 不是合法的 HTTP 头名: {}",
                name,
                e
            )
        })?;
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
        Ok(Arc::new(RateLimitPlugin {
            runtime: ArcSwap::new(Arc::new(RateLimitRuntimeConfig {
                template,
                algorithm_spec: config.algorithm,
                key_spec: config.key,
                rejected_status: config.rejected_status,
                rejected_message: bytes::Bytes::from(config.rejected_message),
            })),
            entries: DashMap::new(),
            entry_count: AtomicUsize::new(0),
            last_evict: parking_lot::Mutex::new(None),
        }))
    }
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
