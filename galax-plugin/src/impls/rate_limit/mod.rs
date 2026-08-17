use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;

use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};

mod limiter;
mod sliding_window;
mod token_bucket;

use limiter::{KeySpec, RateLimitDecision, RateLimiter};
use sliding_window::SlidingWindowLimiter;
use token_bucket::TokenBucketLimiter;

/// 限流算法配置规格。
#[derive(Debug, Clone, Deserialize)]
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
pub struct RateLimitPlugin {
    /// 模板限流器,用于为新 key 克隆出配置相同、状态独立的实例。
    template: Arc<dyn RateLimiter>,
    /// 限流 key 维度。`None` 表示不区分请求方,所有请求共用一个桶。
    key_spec: Option<KeySpec>,
    /// 被限流时返回的状态码。
    rejected_status: u16,
    /// 被限流时返回的响应体(构建期预构建为 Bytes, 拒绝路径共享只读配置，零拷贝)。
    rejected_message: bytes::Bytes,
    /// key → 限流条目并发分片映射 (DashMap)。实现零全局写锁的高并发查找与分片隔离。
    entries: DashMap<String, Entry>,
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
        let excess = self.entries.len().saturating_sub(MAX_ENTRIES);
        if excess == 0 {
            return;
        }
        // 收集 (key, last_access) 候选并按 last_access 升序取最旧的 excess 个淘汰。
        // 需 owned key:DashMap 移除须在释放只读借用之后。1 次/秒的频率下
        // 全量收集 + 排序的开销可接受。
        let mut candidates: Vec<(String, Instant)> = self
            .entries
            .iter()
            .map(|e| (e.key().clone(), e.value().last_access))
            .collect();
        candidates.sort_unstable_by_key(|(_, t)| *t);
        let to_evict: Vec<String> = candidates
            .into_iter()
            .take(excess)
            .map(|(k, _)| k)
            .collect();
        for k in &to_evict {
            self.entries.remove(k);
        }
        log::info!(
            "限流插件 DashMap 触发 LRU 硬淘汰:淘汰 {} 个 key(超上限 {} 个),当前 {} 个",
            to_evict.len(),
            excess,
            self.entries.len()
        );
    }
}

#[async_trait]
impl GatewayPlugin for RateLimitPlugin {
    fn name(&self) -> &str {
        "RateLimit"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        // 提取限流 key 与可读标签。key 为 None 时所有请求共用 SHARED_KEY 单桶。
        let (key, key_label): (Cow<'_, str>, &str) = match &self.key_spec {
            None => (Cow::Borrowed(SHARED_KEY), "all"), // 零堆分配，共用静态字符串
            Some(spec) => (spec.extract(session), spec.label()),
        };
        let now = Instant::now();

        if self.entries.len() > MAX_ENTRIES {
            self.evict_idle(now);
        }

        // 使用 DashMap 分片互斥读写锁获取/插入 Entry，不同 Shard 互不阻塞。
        // entry() + or_insert_with 原子插入:同一新 key 的并发首请求不会各自创建
        // 满桶互相覆盖(旧实现 get_mut 失败后 insert,后写覆盖先写,超放行容量×2)。
        let limiter = if let Some(mut entry) = self.entries.get_mut(key.as_ref()) {
            entry.last_access = now;
            entry.limiter.clone()
        } else {
            let mut entry = self
                .entries
                .entry(key.into_owned())
                .or_insert_with(|| Entry {
                    limiter: self.template.new_instance(),
                    last_access: now,
                });
            entry.last_access = now;
            entry.limiter.clone()
        };

        let decision = limiter.try_acquire();

        match decision {
            RateLimitDecision::Allowed => Ok(PluginAction::Continue),
            RateLimitDecision::Denied { retry_after_ms } => {
                // 拒绝路径按请求频率打 warn 会刷屏(限流正是攻击/峰值期,
                // 每请求一条 warn 构成日志 DoS,与 404 路径降级 debug 同口径);
                // 拦截总量由 PLUGIN_SHORT_CIRCUITS 指标与 429 响应承载,
                // 日志仅用于按需排查,降为 debug。
                log::debug!(
                    "RateLimit 插件拦截: key 维度={} 算法={} 触发限流,建议 {} 毫秒后重试",
                    key_label,
                    self.template.algorithm(),
                    retry_after_ms.unwrap_or(0)
                );
                // 构造带 Retry-After 头的短路响应
                let mut headers = HashMap::new();
                if let Some(ms) = retry_after_ms {
                    // Retry-After 按 HTTP 规范以秒为单位,向上取整
                    let secs = ((ms as f64) / 1000.0).ceil() as u64;
                    if secs > 0 {
                        headers.insert("Retry-After".to_string(), secs.to_string());
                    }
                }
                let reason = format!(
                    "限流触发: key维度={}, 算法={}, 建议 {}ms 后重试",
                    key_label,
                    self.template.algorithm(),
                    retry_after_ms.unwrap_or(0)
                );
                Ok(PluginAction::ShortCircuit {
                    status: self.rejected_status,
                    body: self.rejected_message.clone(),
                    headers: if headers.is_empty() {
                        None
                    } else {
                        Some(headers)
                    },
                    reason: Some(reason),
                })
            }
        }
    }
}

impl GatewayPluginWithConfig for RateLimitPlugin {
    type Config = RateLimitConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        // 被限流的响应若以 2xx 下发,客户端与监控层会把它当成功处理,限流语义
        // 被完全掩盖(circuit_breaker 的 fallback_status 已拒绝 2xx,此处对齐)。
        // 1xx 同理:信息性响应无 body 语义。仅允许 3xx-5xx。
        if !(300..600).contains(&config.rejected_status) {
            anyhow::bail!(
                "限流插件配置无效: rejected_status({}) 必须在 300..=599 范围内,\
                 2xx 会被客户端当作成功、1xx 无响应体语义",
                config.rejected_status
            );
        }
        // KeySpec::Header 的头名构建期校验:非法头名(空格等)在运行期经
        // http crate 隐式转换后 `headers.get` 恒返回 None,所有请求落入
        // "missing" 共享桶——按用户限流静默退化为全网关共享配额,配置错误
        // 不报错、语义大变(与 FaultInjection 的 match_header 校验同口径)。
        if let Some(KeySpec::Header { name }) = &config.key {
            http::header::HeaderName::from_str(name).map_err(|e| {
                anyhow::anyhow!(
                    "限流 key.header.name [{}] 不是合法的 HTTP 头名: {}",
                    name,
                    e
                )
            })?;
        }
        let template = Self::build_template(&config.algorithm)?;
        Ok(Arc::new(RateLimitPlugin {
            template,
            key_spec: config.key,
            rejected_status: config.rejected_status,
            rejected_message: bytes::Bytes::from(config.rejected_message),
            entries: DashMap::new(),
            last_evict: parking_lot::Mutex::new(None),
        }))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RateLimitPlugin>::new("RateLimit") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_key_defaults_to_none_when_omitted() {
        // 模拟 AutoPluginCreator::create 的反序列化路径(serde_json::from_value)
        let args = serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 100, "refill_rate": 10 }
        });
        let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
        assert!(cfg.key.is_none(), "key 省略时应为 None");
        assert_eq!(cfg.rejected_status, 429, "rejected_status 应取默认 429");
    }

    #[test]
    fn test_config_key_parses_ip() {
        let args = serde_json::json!({
            "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
            "key": { "type": "Ip" }
        });
        let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
        // 默认不信任代理头:直连场景客户端伪造 X-Forwarded-For 无法绕过限流
        assert_eq!(
            cfg.key,
            Some(KeySpec::Ip {
                trust_x_forwarded_for: false
            })
        );
    }

    #[test]
    fn test_config_key_parses_ip_with_trust_flag() {
        let args = serde_json::json!({
            "algorithm": { "type": "SlidingWindow", "window_ms": 1000, "max_requests": 100 },
            "key": { "type": "Ip", "trust_x_forwarded_for": true }
        });
        let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
        assert_eq!(
            cfg.key,
            Some(KeySpec::Ip {
                trust_x_forwarded_for: true
            })
        );
    }

    #[test]
    fn test_config_key_parses_header() {
        let args = serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 },
            "key": { "type": "Header", "name": "X-User-Id" }
        });
        let cfg: RateLimitConfig = serde_json::from_value(args).unwrap();
        assert_eq!(
            cfg.key,
            Some(KeySpec::Header {
                name: "X-User-Id".to_string()
            })
        );
    }

    #[test]
    fn test_build_template_rejects_zero_capacity() {
        let spec = AlgorithmSpec::TokenBucket {
            capacity: 0,
            refill_rate: 10,
        };
        assert!(RateLimitPlugin::build_template(&spec).is_err());
    }

    #[test]
    fn test_build_template_rejects_zero_refill_rate() {
        let spec = AlgorithmSpec::TokenBucket {
            capacity: 100,
            refill_rate: 0,
        };
        assert!(RateLimitPlugin::build_template(&spec).is_err());
    }

    #[test]
    fn test_build_template_rejects_zero_window() {
        let spec = AlgorithmSpec::SlidingWindow {
            window_ms: 0,
            max_requests: 10,
        };
        assert!(RateLimitPlugin::build_template(&spec).is_err());
    }

    /// 回归:超限状态下的空闲清理必须降频——若每请求全表 retain,
    /// 攻击者保持活跃 key 即可让每次请求触发全表遍历与日志刷屏(二次 DoS)。
    #[test]
    fn test_evict_idle_rate_limited() {
        let plugin = RateLimitPlugin {
            template: Arc::new(TokenBucketLimiter::new(10, 1.0)),
            key_spec: None,
            rejected_status: 429,
            rejected_message: bytes::Bytes::from_static(b"x"),
            entries: DashMap::new(),
            last_evict: parking_lot::Mutex::new(None),
        };
        let base = Instant::now();
        let now = base + Duration::from_secs(1000);
        let idle_ts = base; // 相当于 now - 1000s，安全超期且避免开机时间不足触发 Instant 减法下溢

        // 第一次触发:移除超时条目
        plugin.entries.insert(
            "a".to_string(),
            Entry {
                limiter: plugin.template.new_instance(),
                last_access: idle_ts,
            },
        );
        plugin.evict_idle(now);
        assert!(plugin.entries.is_empty(), "首次清理应移除超时条目");

        // 间隔不足 EVICT_MIN_INTERVAL 的第二次触发:闸门跳过,条目保留
        plugin.entries.insert(
            "b".to_string(),
            Entry {
                limiter: plugin.template.new_instance(),
                last_access: idle_ts,
            },
        );
        plugin.evict_idle(now + Duration::from_millis(100));
        assert!(
            plugin.entries.contains_key("b"),
            "未到最小间隔的清理应被闸门跳过,不得全表 retain"
        );
    }

    #[test]
    fn test_create_with_config_rejects_2xx_rejected_status() {
        // 2xx 被限流的响应会被客户端当成功,限流语义被掩盖
        let config = RateLimitConfig {
            algorithm: AlgorithmSpec::SlidingWindow {
                window_ms: 1000,
                max_requests: 10,
            },
            key: None,
            rejected_status: 200,
            rejected_message: default_rejected_message(),
        };
        let err = RateLimitPlugin::create_with_config(config)
            .err()
            .expect("2xx rejected_status 应拒绝");
        assert!(format!("{err}").contains("rejected_status"));

        // 1xx 无 body 语义,同样拒绝;3xx-5xx 通过
        let config = RateLimitConfig {
            algorithm: AlgorithmSpec::SlidingWindow {
                window_ms: 1000,
                max_requests: 10,
            },
            key: None,
            rejected_status: 100,
            rejected_message: default_rejected_message(),
        };
        assert!(
            RateLimitPlugin::create_with_config(config).is_err(),
            "1xx rejected_status 应拒绝"
        );
        let config = RateLimitConfig {
            algorithm: AlgorithmSpec::SlidingWindow {
                window_ms: 1000,
                max_requests: 10,
            },
            key: None,
            rejected_status: 429,
            rejected_message: default_rejected_message(),
        };
        assert!(RateLimitPlugin::create_with_config(config).is_ok());
    }

    #[test]
    fn test_build_template_rejects_zero_max_requests() {
        let spec = AlgorithmSpec::SlidingWindow {
            window_ms: 1000,
            max_requests: 0,
        };
        assert!(RateLimitPlugin::build_template(&spec).is_err());
    }
}
