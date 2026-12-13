use super::client_ip::resolve_client_ip;
use crate::context::PluginCtx;
use crate::impls::default_503;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

fn default_concurrency_reject_msg() -> String {
    "Service Unavailable: concurrency limit exceeded".to_string()
}

/// 最大可追踪的不同客户端 IP 数量上限，防止 DashMap 无限制膨胀 (RES-2)
const MAX_TRACKED_IPS: usize = 10000;
/// IP 映射表满载后触发全表清理的最小冷却窗口（毫秒），防止攻击者保持满表并发下每请求全分片扫描。
const IP_EVICT_COOLDOWN_MS: u64 = 1000;

/// 并发限制维度
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyKeyType {
    #[default]
    Global,
    Ip,
}

/// 并发限制插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct ConcurrencyLimitConfig {
    /// 最大并发在途请求数
    pub max_concurrency: usize,
    /// 并发限制维度：Global（全局）或 Ip（按客户端真实 IP）
    #[serde(default)]
    pub key_type: ConcurrencyKeyType,
    /// 是否信任 X-Forwarded-For 与 X-Real-IP 等代理头（SEC-4），默认 false
    #[serde(default)]
    pub trust_x_forwarded_for: bool,
    /// 超出并发限制时的拒绝状态码，默认 503
    #[serde(default = "default_503")]
    pub reject_status: u16,
    /// 超出并发限制时的拒绝消息
    #[serde(default = "default_concurrency_reject_msg")]
    pub reject_message: String,
}

/// 带近似原子计数与冷却闸门的 IP 并发追踪表，消灭热路径 `DashMap::len()` 全分片锁扫描与满表清理风暴。
struct IpCounterTable {
    map: DashMap<IpAddr, Arc<AtomicUsize>>,
    count: AtomicUsize,
    created_at: Instant,
    last_evict_ms: AtomicU64,
}

impl IpCounterTable {
    fn new() -> Self {
        Self {
            map: DashMap::new(),
            count: AtomicUsize::new(0),
            created_at: Instant::now(),
            last_evict_ms: AtomicU64::new(0),
        }
    }

    fn try_acquire_evict_cooldown(&self) -> bool {
        let now_ms = u64::try_from(self.created_at.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(IP_EVICT_COOLDOWN_MS);
        let prev = self.last_evict_ms.load(Ordering::Relaxed);
        if prev != 0 && now_ms.saturating_sub(prev) < IP_EVICT_COOLDOWN_MS {
            return false;
        }
        self.last_evict_ms
            .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }
}

type IpGuardInfo = Option<(IpAddr, Arc<IpCounterTable>)>;

/// 状态守卫：确保请求结束时仅递减一次并发计数，且计数归零时主动清理 IP 记录
struct ConcurrencyGuard {
    counter: Arc<AtomicUsize>,
    ip_info: IpGuardInfo,
    decremented: AtomicBool,
}

impl ConcurrencyGuard {
    fn new(counter: Arc<AtomicUsize>, ip_info: IpGuardInfo) -> Self {
        Self {
            counter,
            ip_info,
            decremented: AtomicBool::new(false),
        }
    }

    fn release(&self) {
        if !self.decremented.swap(true, Ordering::Relaxed) {
            // 安全递减，防止极端异常下 usize 下溢 (问题 22)
            let prev = galax_model::atomic_saturating_dec(&self.counter, Ordering::Relaxed);
            // 当计数归零时，若为 IP 计数器则主动淘汰条目防止内存泄漏 (RES-2)
            if prev <= 1
                && let Some((ip, ref table)) = self.ip_info
                && table
                    .map
                    .remove_if(&ip, |_k, v| v.load(Ordering::Relaxed) == 0)
                    .is_some()
            {
                galax_model::atomic_saturating_dec(&table.count, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for ConcurrencyGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// 并发限制插件：限制同一时刻处理中的在途请求数，超出阈值直接快速失败熔断，保护后端免于过载雪崩。
pub struct ConcurrencyLimitPlugin {
    max_concurrency: usize,
    key_type: ConcurrencyKeyType,
    trust_xff: bool,
    global_counter: Arc<AtomicUsize>,
    ip_table: Arc<IpCounterTable>,
    reject_status: u16,
    reject_body: bytes::Bytes,
}

impl ConcurrencyLimitPlugin {
    /// 校验并发限制配置字段合法性（无副作用，供构建、热更新与预检复用）。
    fn validate_config_fields(config: &ConcurrencyLimitConfig) -> anyhow::Result<()> {
        if config.max_concurrency == 0 {
            anyhow::bail!("max_concurrency 必须大于 0");
        }
        if !(400..=599).contains(&config.reject_status) {
            anyhow::bail!("reject_status 必须在 400..=599 之间");
        }
        Ok(())
    }

    pub fn new(config: ConcurrencyLimitConfig) -> anyhow::Result<Self> {
        Self::validate_config_fields(&config)?;

        let reject_body =
            PluginAction::reject_json_bytes("Too Many Requests", &config.reject_message);

        Ok(Self {
            max_concurrency: config.max_concurrency,
            key_type: config.key_type,
            trust_xff: config.trust_x_forwarded_for,
            global_counter: Arc::new(AtomicUsize::new(0)),
            ip_table: Arc::new(IpCounterTable::new()),
            reject_status: config.reject_status,
            reject_body,
        })
    }

    /// 获取或创建指定 IP 的并发计数器，带 O(1) 容量探测与清理冷却保护 (RES-2)
    fn get_ip_counter(&self, ip: IpAddr) -> Option<Arc<AtomicUsize>> {
        if let Some(c) = self.ip_table.map.get(&ip) {
            return Some(c.clone());
        }

        if self.ip_table.count.load(Ordering::Relaxed) >= MAX_TRACKED_IPS {
            if !self.ip_table.try_acquire_evict_cooldown() {
                return None;
            }
            // 仅在冷却期到期时清理一轮计数已为 0 的条目，并重算准确原子计数
            self.ip_table
                .map
                .retain(|_, v| v.load(Ordering::Relaxed) > 0);
            let remaining = self.ip_table.map.len();
            self.ip_table.count.store(remaining, Ordering::Relaxed);
            if remaining >= MAX_TRACKED_IPS {
                log::warn!("ConcurrencyLimit: 追踪的客户端 IP 数量达到上限, 触发安全保护");
                return None;
            }
        }

        let mut inserted = false;
        let counter = self
            .ip_table
            .map
            .entry(ip)
            .or_insert_with(|| {
                inserted = true;
                Arc::new(AtomicUsize::new(0))
            })
            .clone();
        if inserted {
            self.ip_table.count.fetch_add(1, Ordering::Relaxed);
        }
        Some(counter)
    }
}
impl GatewayPlugin for ConcurrencyLimitPlugin {
    fn name(&self) -> &'static str {
        "ConcurrencyLimit"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::LOGGING
    }

    fn fork_with_config(
        &self,
        args: Option<&serde_json::Value>,
    ) -> crate::PluginResult<Option<Arc<dyn GatewayPlugin>>> {
        let cfg: ConcurrencyLimitConfig = crate::parse_plugin_config("ConcurrencyLimit", args)?;
        Self::validate_config_fields(&cfg)?;
        if cfg.key_type != self.key_type || cfg.trust_x_forwarded_for != self.trust_xff {
            return Ok(None);
        }
        let mut plugin = Self::new(cfg)?;
        plugin.global_counter = self.global_counter.clone();
        plugin.ip_table = self.ip_table.clone();
        Ok(Some(Arc::new(plugin)))
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let (counter, ip_info) = match self.key_type {
                ConcurrencyKeyType::Global => (self.global_counter.clone(), None),
                ConcurrencyKeyType::Ip => {
                    let Some(client_ip) = resolve_client_ip(session, self.trust_xff) else {
                        log::warn!(
                            "ConcurrencyLimit: 无法解析客户端 IP，直接拒绝请求以防共享未指定 IP 桶耗尽配额"
                        );
                        return Ok(PluginAction::ShortCircuit {
                            status: self.reject_status,
                            body: self.reject_body.clone(),
                            headers: None,
                            reason: Some(Cow::Borrowed("无法解析客户端 IP 地址")),
                        });
                    };
                    let c = match self.get_ip_counter(client_ip) {
                        Some(c) => c,
                        None => {
                            return Ok(PluginAction::ShortCircuit {
                                status: self.reject_status,
                                body: self.reject_body.clone(),
                                headers: None,
                                reason: Some(Cow::Borrowed("并发限制 IP 映射表容量已满")),
                            });
                        }
                    };
                    (c, Some((client_ip, self.ip_table.clone())))
                }
            };

            let max_concurrency = self.max_concurrency;
            // 尝试 CAS 递增并发计数
            loop {
                let current = counter.load(Ordering::Relaxed);
                if current >= max_concurrency {
                    log::warn!(
                        "ConcurrencyLimit: 当前并发数 [{}] 达到上限 [{}], 触发限制拒绝",
                        current,
                        max_concurrency
                    );
                    return Ok(PluginAction::ShortCircuit {
                        status: self.reject_status,
                        body: self.reject_body.clone(),
                        headers: None,
                        reason: Some(Cow::Owned(format!(
                            "并发请求数达到上限 (当前: {}, 上限: {})",
                            current, max_concurrency
                        ))),
                    });
                }

                if counter
                    .compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    break;
                }
            }

            // 成功占用并发槽位，注入守卫
            ctx.set_state(ConcurrencyGuard::new(counter, ip_info));

            Ok(PluginAction::Continue)
        })())
    }

    fn logging(&self, _session: &mut Session, ctx: &mut PluginCtx) {
        if let Some(guard) = ctx.get_state::<ConcurrencyGuard>() {
            guard.release();
        }
    }
}

impl GatewayPluginWithConfig for ConcurrencyLimitPlugin {
    type Config = ConcurrencyLimitConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        Self::validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    ConcurrencyLimitPlugin,
    "ConcurrencyLimit",
    "并发限制 (ConcurrencyLimit)",
    "限制同一时刻网关处理中的在途并发请求数，支持全局和客户端 IP 两种维度，超限快速失败保护后端。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_concurrency_limit_config_deserialization() {
        let json = serde_json::json!({
            "max_concurrency": 50,
            "key_type": "ip",
            "trust_x_forwarded_for": true,
            "reject_status": 503,
            "reject_message": "Too many concurrent connections"
        });
        let config: ConcurrencyLimitConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.max_concurrency, 50);
        assert_eq!(config.key_type, ConcurrencyKeyType::Ip);
        assert!(config.trust_x_forwarded_for);
        assert_eq!(config.reject_status, 503);

        let plugin = ConcurrencyLimitPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_concurrency_guard_release_idempotency_and_cleanup() {
        let ip_table = Arc::new(IpCounterTable::new());
        let ip = "192.168.1.1".parse::<IpAddr>().unwrap();
        let counter = Arc::new(AtomicUsize::new(1));
        ip_table.map.insert(ip, counter.clone());
        ip_table.count.store(1, Ordering::Relaxed);

        let guard = ConcurrencyGuard::new(counter.clone(), Some((ip, ip_table.clone())));

        guard.release();
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        // 归零后已从 map 移除并扣减原子计数
        assert!(!ip_table.map.contains_key(&ip));
        assert_eq!(ip_table.count.load(Ordering::Relaxed), 0);

        // 重复释放幂等
        guard.release();
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_ip_table_evict_cooldown_skips_redundant_full_scan() {
        let plugin = ConcurrencyLimitPlugin::new(ConcurrencyLimitConfig {
            max_concurrency: 10,
            key_type: ConcurrencyKeyType::Ip,
            trust_x_forwarded_for: false,
            reject_status: 503,
            reject_message: "busy".to_string(),
        })
        .unwrap();
        let stale_ip: IpAddr = "10.0.0.1".parse().unwrap();
        plugin
            .ip_table
            .map
            .insert(stale_ip, Arc::new(AtomicUsize::new(0)));
        // 模拟已处于冷却期内且计数触达上限：必须直接拒绝而不得扫表清理 stale_ip
        plugin
            .ip_table
            .count
            .store(MAX_TRACKED_IPS, Ordering::Relaxed);
        let now_ms = u64::try_from(plugin.ip_table.created_at.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(IP_EVICT_COOLDOWN_MS);
        plugin
            .ip_table
            .last_evict_ms
            .store(now_ms, Ordering::Relaxed);

        assert!(plugin.get_ip_counter("10.0.0.2".parse().unwrap()).is_none());
        assert!(
            plugin.ip_table.map.contains_key(&stale_ip),
            "冷却期内不得触发全表 retain 扫描"
        );
    }
}
