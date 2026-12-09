use super::client_ip::resolve_client_ip;
use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn default_503() -> u16 {
    503
}

fn default_concurrency_reject_msg() -> String {
    "Service Unavailable: concurrency limit exceeded".to_string()
}

/// 最大可追踪的不同客户端 IP 数量上限，防止 DashMap 无限制膨胀 (RES-2)
const MAX_TRACKED_IPS: usize = 10000;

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

type IpCounterMap = Arc<DashMap<IpAddr, Arc<AtomicUsize>>>;
type IpGuardInfo = Option<(IpAddr, IpCounterMap)>;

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
            let prev = galax_common::atomic_saturating_dec(&self.counter, Ordering::Relaxed);
            // 当计数归零时，若为 IP 计数器则主动淘汰条目防止内存泄漏 (RES-2)
            if prev <= 1 {
                if let Some((ip, ref map)) = self.ip_info {
                    map.remove_if(&ip, |_k, v| v.load(Ordering::Relaxed) == 0);
                }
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
    max_concurrency: AtomicUsize,
    key_type: ConcurrencyKeyType,
    trust_xff: bool,
    global_counter: Arc<AtomicUsize>,
    ip_counters: Arc<DashMap<IpAddr, Arc<AtomicUsize>>>,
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

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });
        let reject_body = bytes::Bytes::from(reject_json.to_string());

        Ok(Self {
            max_concurrency: AtomicUsize::new(config.max_concurrency),
            key_type: config.key_type,
            trust_xff: config.trust_x_forwarded_for,
            global_counter: Arc::new(AtomicUsize::new(0)),
            ip_counters: Arc::new(DashMap::new()),
            reject_status: config.reject_status,
            reject_body,
        })
    }

    /// 获取或创建指定 IP 的并发计数器，带容量上限与清理保护 (RES-2)
    fn get_ip_counter(&self, ip: IpAddr) -> Option<Arc<AtomicUsize>> {
        if let Some(c) = self.ip_counters.get(&ip) {
            return Some(c.clone());
        }

        if self.ip_counters.len() >= MAX_TRACKED_IPS {
            // 容量满时先清理一轮计数已为 0 的条目
            self.ip_counters
                .retain(|_, v| v.load(Ordering::Relaxed) > 0);
            if self.ip_counters.len() >= MAX_TRACKED_IPS {
                log::warn!("ConcurrencyLimit: 追踪的客户端 IP 数量达到上限, 触发安全保护");
                return None;
            }
        }

        Some(
            self.ip_counters
                .entry(ip)
                .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
                .clone(),
        )
    }
}
impl GatewayPlugin for ConcurrencyLimitPlugin {
    fn name(&self) -> &str {
        "ConcurrencyLimit"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::LOGGING
    }

    fn try_reconfigure(&self, args: Option<&serde_json::Value>) -> crate::PluginResult<bool> {
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(v) => v.clone(),
        };
        let cfg: ConcurrencyLimitConfig = serde_json::from_value(val)?;
        if cfg.max_concurrency == 0 || !(400..=599).contains(&cfg.reject_status) {
            return Ok(false);
        }
        let expected_body = serde_json::json!({
            "code": cfg.reject_status,
            "message": cfg.reject_message,
        })
        .to_string();
        if cfg.key_type != self.key_type
            || cfg.trust_x_forwarded_for != self.trust_xff
            || cfg.reject_status != self.reject_status
            || expected_body.as_bytes() != self.reject_body.as_ref()
        {
            return Ok(false);
        }
        self.max_concurrency
            .store(cfg.max_concurrency, Ordering::Relaxed);
        Ok(true)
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
                            reason: Some("无法解析客户端 IP 地址".to_string()),
                        });
                    };
                    let c = match self.get_ip_counter(client_ip) {
                        Some(c) => c,
                        None => {
                            return Ok(PluginAction::ShortCircuit {
                                status: self.reject_status,
                                body: self.reject_body.clone(),
                                headers: None,
                                reason: Some("并发限制 IP 映射表容量已满".to_string()),
                            });
                        }
                    };
                    (c, Some((client_ip, self.ip_counters.clone())))
                }
            };

            let max_concurrency = self.max_concurrency.load(Ordering::Relaxed);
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
                        reason: Some(format!(
                            "并发请求数达到上限 (当前: {}, 上限: {})",
                            current, max_concurrency
                        )),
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
        let ip_map = Arc::new(DashMap::new());
        let ip = "192.168.1.1".parse::<IpAddr>().unwrap();
        let counter = Arc::new(AtomicUsize::new(1));
        ip_map.insert(ip, counter.clone());

        let guard = ConcurrencyGuard::new(counter.clone(), Some((ip, ip_map.clone())));

        guard.release();
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        // 归零后已从 map 移除
        assert!(!ip_map.contains_key(&ip));

        // 重复释放幂等
        guard.release();
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}
