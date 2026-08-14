use super::client_ip::resolve_client_ip;
use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use dashmap::DashMap;
use pingora::proxy::Session;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn default_503() -> u16 {
    503
}

fn default_concurrency_reject_msg() -> String {
    "Service Unavailable: concurrency limit exceeded".to_string()
}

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
    /// 超出并发限制时的拒绝状态码，默认 503
    #[serde(default = "default_503")]
    pub reject_status: u16,
    /// 超出并发限制时的拒绝消息
    #[serde(default = "default_concurrency_reject_msg")]
    pub reject_message: String,
}

/// 状态守卫：确保请求结束时仅递减一次并发计数
struct ConcurrencyGuard {
    counter: Arc<AtomicUsize>,
    decremented: AtomicBool,
}

impl ConcurrencyGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        Self {
            counter,
            decremented: AtomicBool::new(false),
        }
    }

    fn release(&self) {
        if !self.decremented.swap(true, Ordering::SeqCst) {
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// 并发限制插件：限制同一时刻处理中的在途请求数，超出阈值直接快速失败熔断，保护后端免于过载雪崩。
pub struct ConcurrencyLimitPlugin {
    max_concurrency: usize,
    key_type: ConcurrencyKeyType,
    global_counter: Arc<AtomicUsize>,
    ip_counters: Arc<DashMap<IpAddr, Arc<AtomicUsize>>>,
    reject_status: u16,
    reject_body: Arc<str>,
}

impl ConcurrencyLimitPlugin {
    pub fn new(config: ConcurrencyLimitConfig) -> anyhow::Result<Self> {
        if config.max_concurrency == 0 {
            anyhow::bail!("max_concurrency 必须大于 0");
        }
        if !(400..=599).contains(&config.reject_status) {
            anyhow::bail!("reject_status 必须在 400..=599 之间");
        }

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });
        let reject_body = Arc::from(reject_json.to_string().as_str());

        Ok(Self {
            max_concurrency: config.max_concurrency,
            key_type: config.key_type,
            global_counter: Arc::new(AtomicUsize::new(0)),
            ip_counters: Arc::new(DashMap::new()),
            reject_status: config.reject_status,
            reject_body,
        })
    }

    /// 获取或创建指定 IP 的并发计数器
    fn get_ip_counter(&self, ip: IpAddr) -> Arc<AtomicUsize> {
        self.ip_counters
            .entry(ip)
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone()
    }
}

#[async_trait]
impl GatewayPlugin for ConcurrencyLimitPlugin {
    fn name(&self) -> &str {
        "ConcurrencyLimit"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let counter = match self.key_type {
            ConcurrencyKeyType::Global => self.global_counter.clone(),
            ConcurrencyKeyType::Ip => {
                let client_ip =
                    resolve_client_ip(session, true).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                self.get_ip_counter(client_ip)
            }
        };

        // 尝试 CAS 递增并发计数
        loop {
            let current = counter.load(Ordering::SeqCst);
            if current >= self.max_concurrency {
                log::warn!(
                    "ConcurrencyLimit: 当前并发数 [{}] 达到上限 [{}], 触发限制拒绝",
                    current,
                    self.max_concurrency
                );
                return Ok(PluginAction::ShortCircuit {
                    status: self.reject_status,
                    body: self.reject_body.clone(),
                    headers: None,
                });
            }

            if counter
                .compare_exchange_weak(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }

        // 成功占用并发槽位，注入守卫
        ctx.protocol_state = Some(Box::new(ConcurrencyGuard::new(counter)));

        Ok(PluginAction::Continue)
    }

    async fn logging(&self, _session: &mut Session, ctx: &mut GatewayCtx) {
        if let Some(state_any) = &ctx.protocol_state {
            if let Some(guard) = state_any.downcast_ref::<ConcurrencyGuard>() {
                guard.release();
            }
        }
    }
}

impl GatewayPluginWithConfig for ConcurrencyLimitPlugin {
    type Config = ConcurrencyLimitConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<ConcurrencyLimitPlugin>::new("ConcurrencyLimit") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_concurrency_limit_config_deserialization() {
        let json = serde_json::json!({
            "max_concurrency": 50,
            "key_type": "ip",
            "reject_status": 503,
            "reject_message": "Too many concurrent connections"
        });
        let config: ConcurrencyLimitConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.max_concurrency, 50);
        assert_eq!(config.key_type, ConcurrencyKeyType::Ip);
        assert_eq!(config.reject_status, 503);

        let plugin = ConcurrencyLimitPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_concurrency_guard_release_idempotency() {
        let counter = Arc::new(AtomicUsize::new(5));
        let guard = ConcurrencyGuard::new(counter.clone());

        guard.release();
        assert_eq!(counter.load(Ordering::SeqCst), 4);

        // 重复释放幂等
        guard.release();
        assert_eq!(counter.load(Ordering::SeqCst), 4);
    }
}
