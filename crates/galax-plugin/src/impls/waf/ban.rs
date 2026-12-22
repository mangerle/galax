//! WAF 高频攻击 IP 自动动态封禁（Redis 分布式状态 + 本地有界 TTL 缓存）。
//!
//! # 设计原理（Why）
//! - 请求热路径优先查本地有界 TTL 缓存，避免每请求都等待 Redis 往返；仅缓存未命中时异步查询
//!   Redis 封禁状态，并在确认封禁后立即本地缓存，形成快速拒绝路径；
//! - 攻击风险分通过有界 `mpsc` 通道异步上报后台任务，由后台任务执行原子 Lua 脚本完成
//!   “时间窗累计分 + 阈值触发封禁”，绝不阻塞请求主链路；
//! - 后台任务使用 `CancellationToken` + `JoinHandle` 纳入插件生命周期，插件析构时取消并中止，
//!   避免孤儿任务；Redis 异常默认 FailOpen 放行，并限流输出告警日志防止日志风暴。

use std::fmt::Write;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use galax_plugin_schema::ip_pattern::{
    IpPattern, match_ip, parse_ip_pattern, parse_trusted_proxies,
};
use galax_plugin_schema::waf::{WafAutoBanConfig, WafBanFailurePolicy};
use mini_moka::sync::Cache;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::redis::{RedisScript, RedisService};

const AUTO_BAN_LUA: &str = include_str!("scripts/auto_ban.lua");
const BAN_CACHE_CAPACITY: u64 = 100_000;
const BAN_REPORT_QUEUE_CAPACITY: usize = 256;
const BAN_ERROR_LOG_INTERVAL_MS: u64 = 30_000;

/// 本地封禁状态查询结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BanLookup {
    Banned,
    Allowed,
    Unknown,
}

struct CompiledBanConfig {
    namespace: String,
    timeout: Duration,
    window_ms: i64,
    trigger_score: i64,
    ban_ms: i64,
    ban_secs: u64,
    trust_x_forwarded_for: bool,
    trusted_proxies: Vec<IpPattern>,
    whitelist: Vec<IpPattern>,
    failure_policy: WafBanFailurePolicy,
}

struct BanCaches {
    banned: Cache<IpAddr, ()>,
    allowed: Cache<IpAddr, ()>,
}

impl BanCaches {
    fn new(cache_ttl: Duration) -> Self {
        let build = || {
            Cache::builder()
                .max_capacity(BAN_CACHE_CAPACITY)
                .time_to_live(cache_ttl)
                .build()
        };
        Self {
            banned: build(),
            allowed: build(),
        }
    }
}

struct BanReport {
    ip: IpAddr,
    score: u32,
}

struct ErrorLogThrottle {
    last_ms: AtomicU64,
}

impl ErrorLogThrottle {
    fn new() -> Self {
        Self {
            last_ms: AtomicU64::new(0),
        }
    }

    fn should_log(&self) -> bool {
        let now = now_ms();
        let last = self.last_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < BAN_ERROR_LOG_INTERVAL_MS {
            return false;
        }
        self.last_ms
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }
}

struct BanWorkerCtx {
    redis: Arc<dyn RedisService>,
    config: Arc<CompiledBanConfig>,
    caches: Arc<BanCaches>,
    log_throttle: Arc<ErrorLogThrottle>,
}

impl BanWorkerCtx {
    fn log_error(&self, message: &str) {
        log_worker_error(&self.log_throttle, message);
    }
}

/// 自动封禁运行时句柄（每个插件实例独立持有，热更新淘汰时随插件析构释放）。
pub(crate) struct AutoBan {
    config: Arc<CompiledBanConfig>,
    redis: Arc<dyn RedisService>,
    caches: Arc<BanCaches>,
    sender: OnceLock<Option<mpsc::Sender<BanReport>>>,
    shutdown: CancellationToken,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    log_throttle: Arc<ErrorLogThrottle>,
}

impl AutoBan {
    /// 基于配置与网关 Redis 句柄构造自动封禁运行时。
    ///
    /// # Errors
    /// 未注入 Redis 连接池、可信代理或白名单配置解析失败、时间参数转换失败时返回中文错误。
    pub(crate) fn new(
        config: &WafAutoBanConfig,
        redis: Option<Arc<dyn RedisService>>,
    ) -> anyhow::Result<Self> {
        let redis = redis.ok_or_else(|| {
            anyhow::anyhow!("Waf 配置了 auto_ban 自动封禁，但网关未启用 Redis 连接池")
        })?;
        let trusted_proxies =
            parse_trusted_proxies(config.trust_x_forwarded_for, &config.trusted_proxies)
                .map_err(|error| anyhow::anyhow!("Waf auto_ban 可信代理配置非法: {error}"))?;
        let whitelist = config
            .whitelist
            .iter()
            .map(|pattern| parse_ip_pattern(pattern))
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(|error| anyhow::anyhow!("Waf auto_ban 白名单配置非法: {error}"))?;
        let window_ms = i64::try_from(config.window_secs.saturating_mul(1000))
            .map_err(|_| anyhow::anyhow!("Waf auto_ban.window_secs 超出可表示范围"))?;
        let ban_ms = i64::try_from(config.ban_secs.saturating_mul(1000))
            .map_err(|_| anyhow::anyhow!("Waf auto_ban.ban_secs 超出可表示范围"))?;
        let trigger_score = i64::from(config.trigger_score);
        let compiled = Arc::new(CompiledBanConfig {
            namespace: config.namespace.clone(),
            timeout: Duration::from_millis(config.timeout_ms),
            window_ms,
            trigger_score,
            ban_ms,
            ban_secs: config.ban_secs,
            trust_x_forwarded_for: config.trust_x_forwarded_for,
            trusted_proxies,
            whitelist,
            failure_policy: config.failure_policy,
        });
        let caches = Arc::new(BanCaches::new(Duration::from_secs(config.cache_ttl_secs)));
        Ok(Self {
            config: compiled,
            redis,
            caches,
            sender: OnceLock::new(),
            shutdown: CancellationToken::new(),
            worker: Mutex::new(None),
            log_throttle: Arc::new(ErrorLogThrottle::new()),
        })
    }

    pub(crate) fn trust_x_forwarded_for(&self) -> bool {
        self.config.trust_x_forwarded_for
    }

    pub(crate) fn trusted_proxies(&self) -> &[IpPattern] {
        &self.config.trusted_proxies
    }

    fn is_whitelisted(&self, ip: &IpAddr) -> bool {
        self.config
            .whitelist
            .iter()
            .any(|pattern| match_ip(ip, pattern))
    }

    /// 本地缓存查询：优先白名单，其次正向封禁缓存与负向放行缓存。
    pub(crate) fn lookup_local(&self, ip: IpAddr) -> BanLookup {
        if self.is_whitelisted(&ip) {
            return BanLookup::Allowed;
        }
        if self.caches.banned.get(&ip).is_some() {
            return BanLookup::Banned;
        }
        if self.caches.allowed.get(&ip).is_some() {
            return BanLookup::Allowed;
        }
        BanLookup::Unknown
    }

    /// 查询 Redis 中的封禁状态并回填本地缓存；异常按配置策略降级。
    pub(crate) async fn is_banned_remote(&self, ip: IpAddr) -> bool {
        let key = ban_key(&self.config.namespace, ip);
        match self.redis.get(&key, self.config.timeout).await {
            Ok(Some(raw)) => {
                if parse_ban_value(&raw, now_ms()) {
                    self.caches.banned.insert(ip, ());
                    self.caches.allowed.invalidate(&ip);
                    true
                } else {
                    self.caches.allowed.insert(ip, ());
                    false
                }
            }
            Ok(None) => {
                self.caches.allowed.insert(ip, ());
                false
            }
            Err(error) => {
                log_worker_error(
                    &self.log_throttle,
                    &format!("查询封禁状态失败 [ip={ip}, key={key}]: {error}"),
                );
                match self.config.failure_policy {
                    WafBanFailurePolicy::FailOpen => {
                        self.caches.allowed.insert(ip, ());
                        false
                    }
                    WafBanFailurePolicy::FailClosed => true,
                }
            }
        }
    }

    /// 将一次请求命中的风险分投递到有界后台队列，由后台任务原子累计。
    pub(crate) fn report_attack(&self, ip: IpAddr, score: u32) {
        if score == 0 || self.is_whitelisted(&ip) || self.caches.banned.get(&ip).is_some() {
            return;
        }
        let Some(sender) = self.sender.get_or_init(|| self.start_worker()).as_ref() else {
            return;
        };
        match sender.try_send(BanReport { ip, score }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(report)) => {
                log::debug!(
                    "Waf 自动封禁报告队列已满，丢弃本次风险分 [ip={}, score={}]",
                    report.ip,
                    report.score
                );
            }
            Err(mpsc::error::TrySendError::Closed(report)) => {
                log::debug!(
                    "Waf 自动封禁后台任务已关闭，丢弃本次风险分 [ip={}, score={}]",
                    report.ip,
                    report.score
                );
            }
        }
    }

    fn start_worker(&self) -> Option<mpsc::Sender<BanReport>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (sender, receiver) = mpsc::channel(BAN_REPORT_QUEUE_CAPACITY);
        let ctx = BanWorkerCtx {
            redis: Arc::clone(&self.redis),
            config: Arc::clone(&self.config),
            caches: Arc::clone(&self.caches),
            log_throttle: Arc::clone(&self.log_throttle),
        };
        let shutdown = self.shutdown.clone();
        let handle = runtime.spawn(run_worker(ctx, receiver, shutdown));
        *self.worker.lock() = Some(handle);
        Some(sender)
    }
}

impl Drop for AutoBan {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.worker.lock().take() {
            handle.abort();
        }
    }
}

async fn run_worker(
    ctx: BanWorkerCtx,
    mut receiver: mpsc::Receiver<BanReport>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            maybe_report = receiver.recv() => {
                let Some(report) = maybe_report else { break };
                handle_report(&ctx, report).await;
            }
        }
    }
}

async fn handle_report(ctx: &BanWorkerCtx, report: BanReport) {
    let key = ban_key(&ctx.config.namespace, report.ip);
    let args = [
        ctx.config.trigger_score,
        ctx.config.window_ms,
        ctx.config.ban_ms,
        i64::from(report.score),
    ];
    match ctx
        .redis
        .eval_i64_script(ban_script(), &key, &args, ctx.config.timeout)
        .await
    {
        Ok(values) if values.len() >= 3 => {
            if values[0] != 0 {
                let newly_banned = ctx.caches.banned.get(&report.ip).is_none();
                ctx.caches.banned.insert(report.ip, ());
                ctx.caches.allowed.invalidate(&report.ip);
                if newly_banned {
                    log::warn!(
                        "Waf 动态封禁高频攻击客户端 IP [ip={}, window_score={}, ban_secs={}]",
                        report.ip,
                        values[1],
                        ctx.config.ban_secs
                    );
                }
            } else {
                log::debug!(
                    "Waf 攻击风险分已累计但未达封禁阈值 [ip={}, window_score={}]",
                    report.ip,
                    values[1]
                );
            }
        }
        Ok(values) => ctx.log_error(&format!(
            "自动封禁脚本返回字段不足 [ip={}, fields={}]",
            report.ip,
            values.len()
        )),
        Err(error) => ctx.log_error(&format!(
            "上报攻击风险分失败 [ip={}, key={key}]: {error}",
            report.ip
        )),
    }
}

fn log_worker_error(throttle: &ErrorLogThrottle, message: &str) {
    if throttle.should_log() {
        log::warn!("Waf 动态封禁 Redis 请求失败（同类告警已限流合并）: {message}");
    } else {
        log::debug!("Waf 动态封禁 Redis 请求失败: {message}");
    }
}

fn ban_key(namespace: &str, ip: IpAddr) -> String {
    let mut key = String::with_capacity(8 + namespace.len() + 40);
    key.push_str("waf:ban:");
    key.push_str(namespace);
    key.push(':');
    let _ = write!(&mut key, "{ip}");
    key
}

fn parse_ban_value(raw: &str, now_ms: u64) -> bool {
    let mut parts = raw.split(':');
    let Some(ban_until) = parts.next().and_then(|part| part.parse::<u64>().ok()) else {
        return false;
    };
    if parts.next().is_none() || parts.next().is_none() {
        return false;
    }
    ban_until > now_ms
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn ban_script() -> RedisScript<'static> {
    static SHA1: OnceLock<String> = OnceLock::new();
    let sha1 = SHA1.get_or_init(|| compute_sha1_hex(AUTO_BAN_LUA));
    RedisScript {
        sha1: sha1.as_str(),
        source: AUTO_BAN_LUA,
    }
}

fn compute_sha1_hex(source: &str) -> String {
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, source.as_bytes());
    let mut out = String::with_capacity(hash.as_ref().len() * 2);
    for byte in hash.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ban_value_until_timestamp() {
        assert!(parse_ban_value("2000:1000:30", 1500));
        assert!(!parse_ban_value("1200:1000:30", 1500));
        assert!(!parse_ban_value("0:1000:30", 1500));
        assert!(!parse_ban_value("bad-value", 1500));
        assert!(!parse_ban_value("2000", 1500));
    }

    #[test]
    fn builds_namespaced_ban_key() {
        let ip = "203.0.113.9".parse::<IpAddr>().expect("测试 IP 合法");
        assert_eq!(ban_key("edge", ip), "waf:ban:edge:203.0.113.9");
    }

    #[test]
    fn lua_script_sha1_is_stable_hex() {
        let script = ban_script();
        assert_eq!(script.sha1.len(), 40);
        assert!(script.sha1.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(script.source.contains("redis.call('TIME')"));
    }
}
