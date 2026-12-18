use super::client_ip::resolve_client_ip;
use crate::context::PluginCtx;
use crate::impls::{AtomicReleaseGuard, ReleaseAction};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use galax_plugin_schema::ip_pattern::{IpPattern, parse_trusted_proxies};
use pingora::proxy::Session;
use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub use galax_plugin_schema::concurrency_limit::*;

/// 最大可追踪的不同客户端 IP 数量上限，防止 DashMap 无限制膨胀。
const MAX_TRACKED_IPS: usize = 10_000;

/// IP 并发槽位获取结果。
enum IpAcquireOutcome {
    /// 获取成功。
    Acquired,
    /// 该 IP 在途并发数已达上限。
    LimitExceeded { current: usize },
    /// 活跃追踪 IP 总数达到上限。
    TableFull,
}

/// 分片内原子管理的 IP 并发追踪表。
///
/// # 设计原理（Why）
/// 将 IP 并发计数直接内联为 `DashMap<IpAddr, usize>`，把「查表/建槽 + 上限校验 + 递增」
/// 以及「递减 + 归零移除」全部收敛在同一 `DashMap` 分片锁内线性化执行：
/// 1. 彻底消除原先克隆 `Arc<AtomicUsize>` 后与 `on_release` 归零删除之间的 TOCTOU 竞态；
/// 2. 归零瞬间即在同一分片锁内删除条目，表中永远不存在 0 计数僵尸条目，无需全表 `retain` 扫描；
/// 3. 消灭每 IP 一次 `Arc<AtomicUsize>` 堆分配与原子引用计数开销。
struct IpCounterTable {
    map: DashMap<IpAddr, usize>,
    count: AtomicUsize,
}

impl IpCounterTable {
    fn new() -> Self {
        Self {
            map: DashMap::new(),
            count: AtomicUsize::new(0),
        }
    }

    fn try_acquire(&self, ip: IpAddr, max_concurrency: usize) -> IpAcquireOutcome {
        if let Some(mut entry) = self.map.get_mut(&ip) {
            let current = *entry;
            if current >= max_concurrency {
                return IpAcquireOutcome::LimitExceeded { current };
            }
            *entry = current + 1;
            return IpAcquireOutcome::Acquired;
        }

        match self.map.entry(ip) {
            Entry::Occupied(mut occ) => {
                let current = *occ.get();
                if current >= max_concurrency {
                    return IpAcquireOutcome::LimitExceeded { current };
                }
                *occ.get_mut() = current + 1;
                IpAcquireOutcome::Acquired
            }
            Entry::Vacant(vac) => {
                // 先用 CAS 原子预占容量槽位，再插入新 IP；避免多个新 IP 并发越过
                // 上限检查后各自 fetch_add 使追踪表超过 MAX_TRACKED_IPS。
                loop {
                    let current = self.count.load(Ordering::Acquire);
                    if current >= MAX_TRACKED_IPS {
                        return IpAcquireOutcome::TableFull;
                    }
                    if self
                        .count
                        .compare_exchange_weak(
                            current,
                            current + 1,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        break;
                    }
                }
                vac.insert(1);
                IpAcquireOutcome::Acquired
            }
        }
    }

    fn release(&self, ip: IpAddr) {
        if let Entry::Occupied(mut occ) = self.map.entry(ip) {
            let current = *occ.get();
            if current <= 1 {
                occ.remove();
                galax_model::atomic_saturating_dec(&self.count, Ordering::Relaxed);
            } else {
                *occ.get_mut() = current - 1;
            }
        }
    }
}

/// 并发限制守卫释放目标（强类型区分全局与 IP 维度）。
enum ReleaseTarget {
    Global(Arc<AtomicUsize>),
    Ip {
        ip: IpAddr,
        table: Arc<IpCounterTable>,
    },
}

/// 并发限制守卫载荷：请求结束时仅递减一次并发计数，IP 维度归零时在分片锁内同步清理。
pub(crate) struct ConcurrencyRelease {
    target: ReleaseTarget,
}

impl ReleaseAction for ConcurrencyRelease {
    fn on_release(&self) {
        match &self.target {
            ReleaseTarget::Global(counter) => {
                galax_model::atomic_saturating_dec(counter, Ordering::Relaxed);
            }
            ReleaseTarget::Ip { ip, table } => table.release(*ip),
        }
    }
}

pub(crate) type ConcurrencyGuard = AtomicReleaseGuard<ConcurrencyRelease>;

/// 并发限制插件：限制同一时刻处理中的在途请求数，超出阈值直接快速失败熔断，保护后端免于过载雪崩。
pub struct ConcurrencyLimitPlugin {
    max_concurrency: usize,
    key_type: ConcurrencyKeyType,
    trust_xff: bool,
    trusted_proxies: Vec<IpPattern>,
    global_counter: Arc<AtomicUsize>,
    ip_table: Arc<IpCounterTable>,
    reject_status: u16,
    reject_body: bytes::Bytes,
}

impl ConcurrencyLimitPlugin {
    pub fn new(config: ConcurrencyLimitConfig) -> anyhow::Result<Self> {
        validate_config_fields(&config)?;

        let reject_body =
            PluginAction::reject_json_bytes("Too Many Requests", &config.reject_message);
        let trusted_proxies =
            parse_trusted_proxies(config.trust_x_forwarded_for, &config.trusted_proxies)?;

        Ok(Self {
            max_concurrency: config.max_concurrency,
            key_type: config.key_type,
            trust_xff: config.trust_x_forwarded_for,
            trusted_proxies,
            global_counter: Arc::new(AtomicUsize::new(0)),
            ip_table: Arc::new(IpCounterTable::new()),
            reject_status: config.reject_status,
            reject_body,
        })
    }

    fn try_acquire_global(&self) -> Result<(), usize> {
        let max_concurrency = self.max_concurrency;
        loop {
            let current = self.global_counter.load(Ordering::Relaxed);
            if current >= max_concurrency {
                return Err(current);
            }
            if self
                .global_counter
                .compare_exchange_weak(current, current + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    fn reject_action(&self, reason: Cow<'static, str>) -> PluginAction {
        PluginAction::ShortCircuit {
            status: self.reject_status,
            body: self.reject_body.clone(),
            headers: None,
            reason: Some(reason),
        }
    }
}
impl GatewayPlugin for ConcurrencyLimitPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::LOGGING
    }

    fn fork_with_config(
        &self,
        args: Option<&serde_json::Value>,
    ) -> crate::PluginResult<Option<Arc<dyn GatewayPlugin>>> {
        let cfg: ConcurrencyLimitConfig = crate::parse_plugin_config("ConcurrencyLimit", args)?;
        validate_config_fields(&cfg)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        let trusted_proxies =
            parse_trusted_proxies(cfg.trust_x_forwarded_for, &cfg.trusted_proxies)
                .map_err(|error| crate::PluginError::validation(META.name, error))?;
        if cfg.key_type != self.key_type
            || cfg.trust_x_forwarded_for != self.trust_xff
            || trusted_proxies != self.trusted_proxies
        {
            return Ok(None);
        }
        let mut plugin =
            Self::new(cfg).map_err(|error| crate::PluginError::construction(META.name, error))?;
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
            let target = match self.key_type {
                ConcurrencyKeyType::Global => match self.try_acquire_global() {
                    Ok(()) => ReleaseTarget::Global(self.global_counter.clone()),
                    Err(current) => {
                        log::debug!(
                            "ConcurrencyLimit: 全局并发数 [{}] 达到上限 [{}], 触发限制拒绝",
                            current,
                            self.max_concurrency
                        );
                        return Ok(self.reject_action(Cow::Owned(format!(
                            "并发请求数达到上限 (当前: {}, 上限: {})",
                            current, self.max_concurrency
                        ))));
                    }
                },
                ConcurrencyKeyType::Ip => {
                    let Some(client_ip) =
                        resolve_client_ip(session, ctx, self.trust_xff, &self.trusted_proxies)
                    else {
                        log::debug!(
                            "ConcurrencyLimit: 无法解析客户端 IP，直接拒绝请求以防共享未指定 IP 桶耗尽配额"
                        );
                        return Ok(self.reject_action(Cow::Borrowed("无法解析客户端 IP 地址")));
                    };
                    match self.ip_table.try_acquire(client_ip, self.max_concurrency) {
                        IpAcquireOutcome::Acquired => ReleaseTarget::Ip {
                            ip: client_ip,
                            table: self.ip_table.clone(),
                        },
                        IpAcquireOutcome::LimitExceeded { current } => {
                            log::debug!(
                                "ConcurrencyLimit: IP [{}] 并发数 [{}] 达到上限 [{}], 触发限制拒绝",
                                client_ip,
                                current,
                                self.max_concurrency
                            );
                            return Ok(self.reject_action(Cow::Owned(format!(
                                "并发请求数达到上限 (当前: {}, 上限: {})",
                                current, self.max_concurrency
                            ))));
                        }
                        IpAcquireOutcome::TableFull => {
                            log::debug!(
                                "ConcurrencyLimit: 追踪的客户端 IP 数量达到上限，拒绝新 IP"
                            );
                            return Ok(
                                self.reject_action(Cow::Borrowed("并发限制 IP 映射表容量已满"))
                            );
                        }
                    }
                }
            };

            ctx.set_state(ConcurrencyGuard::new(ConcurrencyRelease { target }));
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config).map_err(|error| {
            crate::PluginError::construction(META.name, error)
        })?))
    }
}

crate::register_plugin!(
    ConcurrencyLimitPlugin,
    galax_plugin_schema::concurrency_limit::META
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
            "trusted_proxies": ["10.0.0.0/8"],
            "reject_status": 503,
            "reject_message": "Too many concurrent connections"
        });
        let config: ConcurrencyLimitConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.max_concurrency, 50);
        assert_eq!(config.key_type, ConcurrencyKeyType::Ip);
        assert!(config.trust_x_forwarded_for);
        assert_eq!(config.trusted_proxies, vec!["10.0.0.0/8".to_string()]);
        assert_eq!(config.reject_status, 503);

        let plugin = ConcurrencyLimitPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_concurrency_limit_rejects_trust_xff_without_trusted_proxies() {
        let json = serde_json::json!({
            "max_concurrency": 10,
            "key_type": "ip",
            "trust_x_forwarded_for": true
        });
        let config: ConcurrencyLimitConfig = serde_json::from_value(json).unwrap();
        let err = validate_config_fields(&config).expect_err("缺少可信代理列表应拒绝");
        assert!(format!("{err:?}").contains("trusted_proxies"));
    }

    #[test]
    fn test_concurrency_guard_release_idempotency_and_cleanup() {
        let ip_table = Arc::new(IpCounterTable::new());
        let ip = "192.168.1.1".parse::<IpAddr>().unwrap();
        assert!(matches!(
            ip_table.try_acquire(ip, 4),
            IpAcquireOutcome::Acquired
        ));
        assert_eq!(ip_table.count.load(Ordering::Relaxed), 1);

        let guard = ConcurrencyGuard::new(ConcurrencyRelease {
            target: ReleaseTarget::Ip {
                ip,
                table: ip_table.clone(),
            },
        });

        guard.release();
        // 归零后已从 map 移除并扣减原子计数
        assert!(!ip_table.map.contains_key(&ip));
        assert_eq!(ip_table.count.load(Ordering::Relaxed), 0);

        // 重复释放幂等
        guard.release();
        assert!(!ip_table.map.contains_key(&ip));
        assert_eq!(ip_table.count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_ip_table_atomic_acquire_and_release_no_toctou() {
        use std::sync::Barrier;

        let table = Arc::new(IpCounterTable::new());
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let max_concurrency = 2;
        let inflight = Arc::new(AtomicUsize::new(0));
        let max_observed = Arc::new(AtomicUsize::new(0));
        let threads = 12;
        let barrier = Arc::new(Barrier::new(threads));

        std::thread::scope(|s| {
            for _ in 0..threads {
                let t = Arc::clone(&table);
                let inf = Arc::clone(&inflight);
                let max_obs = Arc::clone(&max_observed);
                let b = Arc::clone(&barrier);
                s.spawn(move || {
                    b.wait();
                    for _ in 0..500 {
                        if matches!(
                            t.try_acquire(ip, max_concurrency),
                            IpAcquireOutcome::Acquired
                        ) {
                            let cur = inf.fetch_add(1, Ordering::AcqRel) + 1;
                            max_obs.fetch_max(cur, Ordering::AcqRel);
                            std::thread::yield_now();
                            inf.fetch_sub(1, Ordering::AcqRel);
                            t.release(ip);
                        }
                    }
                });
            }
        });

        assert!(
            max_observed.load(Ordering::Acquire) <= max_concurrency,
            "IP 并发限制在高并发归零竞争下绝不得突破 max_concurrency，实测峰值: {}",
            max_observed.load(Ordering::Acquire)
        );
        assert!(table.map.is_empty(), "全部释放后 IP 表必须为空");
        assert_eq!(table.count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_ip_table_rejects_new_ip_when_capacity_full() {
        let table = IpCounterTable::new();
        table.count.store(MAX_TRACKED_IPS, Ordering::Relaxed);
        assert!(matches!(
            table.try_acquire("10.0.0.2".parse().unwrap(), 10),
            IpAcquireOutcome::TableFull
        ));
    }

    #[test]
    fn ip_table_capacity_limit_is_atomic_under_concurrent_new_ips() {
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;
        use std::thread;

        let table = Arc::new(IpCounterTable::new());
        // 先填充到距上限仅剩 4 个槽位
        for i in 0..(MAX_TRACKED_IPS - 4) {
            let ip = IpAddr::V4(Ipv4Addr::from((i as u32) + 1));
            assert!(matches!(
                table.try_acquire(ip, 10),
                IpAcquireOutcome::Acquired
            ));
        }
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let mut handles = Vec::new();
        for i in 0..16u32 {
            let table = Arc::clone(&table);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                table.try_acquire(
                    IpAddr::V4(Ipv4Addr::new(10, 0, (i / 256) as u8, i as u8)),
                    10,
                )
            }));
        }
        let acquired = handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .filter(|outcome| matches!(outcome, IpAcquireOutcome::Acquired))
            .count();
        assert_eq!(acquired, 4, "只剩 4 个槽位时并发新 IP 只应成功 4 个");
        assert_eq!(
            table.count.load(Ordering::Relaxed),
            MAX_TRACKED_IPS,
            "并发预占后追踪计数不得超过上限"
        );
        assert!(table.map.len() <= MAX_TRACKED_IPS);
    }
}
