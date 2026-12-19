//! 主动健康检查抽象契约与状态机（依赖倒置，零 Pingora / TLS 依赖）。
//!
//! # 设计原理（Why）
//! 负载均衡库只关心健康状态机、连续防抖阈值与目标地址映射，不应绑定到特定 HTTP/TLS
//! 协议栈，也不应在库内重复手写 HTTP/1.1 或 TLS 协议解析。本模块通过 [`HealthProbe`]
//! 与 [`HealthProbeFactory`] 将真实网络探活委托给宿主运行时注入（例如 `galax-core` 注入
//! 复用 Pingora OpenSSL/HTTP 栈的探针实现），自身仅提供最小的原生 TCP 探针作为默认回落。
//!
//! # 代价与局限（Trade-offs）
//! 单独使用 `LoadBalancerRegistry::default()` 而未注入自定义工厂时，默认工厂仅执行 TCP
//! 连通性探测；生产网关必须在组装根显式注入支持 HTTP/HTTPS 语义的探针工厂。

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use galax_model::{HealthCheckConfig, HealthCheckType};
use tokio::net::TcpStream;

use crate::node::LbNode;

const DEFAULT_HEALTH_INTERVAL_SECS: u64 = 10;

/// 主动健康检查单次探测返回的异步 Future 类型。
pub type ProbeFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// 主动健康检查单次探测执行器（由宿主运行时实现并注入）。
pub trait HealthProbe: Send + Sync {
    /// 返回健康状态翻转所需的连续成功或失败阈值。
    fn health_threshold(&self, success: bool) -> usize;

    /// 对目标地址执行一次异步探测；成功返回 `Ok(())`，失败返回中文诊断原因。
    fn check<'a>(&'a self, target: SocketAddr) -> ProbeFuture<'a>;

    /// 返回 HTTP/HTTPS 探针生效的 Host/SNI 主机名（TCP 探针返回 `None`）。
    fn effective_host(&self) -> Option<&str> {
        None
    }
}

/// 主动健康检查探针工厂：根据服务配置与主机名构造 [`HealthProbe`]。
pub trait HealthProbeFactory: Send + Sync {
    /// 构建探针实例；配置存在非法路径或 Host 头时实现方应安全降级，不得 panic。
    fn build(&self, cfg: &HealthCheckConfig, host_header: &str) -> Arc<dyn HealthProbe>;
}

/// 默认最小 TCP 探针实现（仅用于未注入自定义探针工厂的独立测试与回落场景）。
struct TcpHealthProbe {
    timeout: Duration,
    consecutive_success: usize,
    consecutive_failure: usize,
}

impl HealthProbe for TcpHealthProbe {
    fn health_threshold(&self, success: bool) -> usize {
        if success {
            self.consecutive_success
        } else {
            self.consecutive_failure
        }
    }

    fn check<'a>(&'a self, target: SocketAddr) -> ProbeFuture<'a> {
        let timeout = self.timeout;
        Box::pin(async move {
            tokio::time::timeout(timeout, TcpStream::connect(target))
                .await
                .map_err(|_| format!("TCP 探活连接超时({timeout:?})"))?
                .map_err(|error| format!("TCP 探活连接失败 [{target}]: {error}"))?;
            Ok(())
        })
    }
}

/// 默认 TCP 探针工厂。
struct DefaultTcpProbeFactory;

impl HealthProbeFactory for DefaultTcpProbeFactory {
    fn build(&self, cfg: &HealthCheckConfig, _host_header: &str) -> Arc<dyn HealthProbe> {
        if matches!(
            cfg.check_type,
            HealthCheckType::Http | HealthCheckType::Https
        ) {
            log::warn!(
                "未注入 HTTP/HTTPS 探针工厂，服务主动健康检查将降级为 TCP 连通性探测 [type={}]",
                cfg.check_type
            );
        }
        Arc::new(TcpHealthProbe {
            timeout: Duration::from_millis(cfg.timeout_ms),
            consecutive_success: cfg.consecutive_success,
            consecutive_failure: cfg.consecutive_failure,
        })
    }
}

/// 返回默认的最小 TCP 探针工厂。
pub(crate) fn default_probe_factory() -> Arc<dyn HealthProbeFactory> {
    Arc::new(DefaultTcpProbeFactory)
}

/// 单个服务的不可变健康检查运行时配置快照，消除多原子字段并发更新的撕裂问题。
#[derive(Clone)]
pub(crate) struct HealthCheckRuntimeConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub parallel: bool,
    /// 主动探测是否按 TLS 协议执行（用于端口 0 回落与探测目标端口判定）
    pub is_tls: bool,
    pub probe_timeout: Duration,
    pub checker: Option<Arc<dyn HealthProbe>>,
    /// 保留原始配置副本，便于在冷启动无实例导致未解析出 `sni_host` 时后续动态重建探针。
    pub raw_config: Option<HealthCheckConfig>,
    /// 标记当前主动 HTTP/HTTPS 探针是否已使用真实 `sni_host` 构建 Host 头。
    pub used_sni: bool,
    /// 当前主动探针构建时使用的主机名（用于日志观测与单元测试验证）。
    pub probe_host: String,
}

impl Default for HealthCheckRuntimeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_secs(DEFAULT_HEALTH_INTERVAL_SECS),
            parallel: false,
            is_tls: false,
            probe_timeout: Duration::from_secs(3),
            checker: None,
            raw_config: None,
            used_sni: false,
            probe_host: String::new(),
        }
    }
}

impl HealthCheckRuntimeConfig {
    /// 根据领域配置、服务名与探针工厂构建完整原子健康检查配置快照。
    pub fn from_config(
        cfg: Option<&HealthCheckConfig>,
        service_name: &str,
        fallback_sni: Option<&str>,
        probe_factory: &dyn HealthProbeFactory,
    ) -> Self {
        let Some(cfg) = cfg else {
            return Self::default();
        };
        let is_tls = cfg.check_type == HealthCheckType::Https;
        let uses_host_header = matches!(
            cfg.check_type,
            HealthCheckType::Http | HealthCheckType::Https
        );
        // 为单次异步探测追加总超时保护（覆盖 DNS/写超时/挂死场景）
        let probe_timeout = Duration::from_millis(cfg.timeout_ms.max(100))
            .saturating_add(Duration::from_millis(500));
        let host_header = fallback_sni.unwrap_or(service_name);
        let checker = probe_factory.build(cfg, host_header);
        Self {
            enabled: true,
            interval: Duration::from_secs(cfg.interval_secs.max(1)),
            parallel: cfg.parallel,
            is_tls,
            probe_timeout,
            checker: Some(checker),
            raw_config: Some(cfg.clone()),
            used_sni: uses_host_header && fallback_sni.is_some(),
            probe_host: host_header.to_string(),
        }
    }
}

const STATE_SHIFT: u32 = 62;
const STATE_UNKNOWN: u64 = 0;
const STATE_HEALTHY: u64 = 1;
const STATE_UNHEALTHY: u64 = 2;
const COUNTER_MASK: u64 = (1u64 << STATE_SHIFT) - 1;

/// 单实例健康状态机（单 `AtomicU64` 位打包实现，零堆分配、无锁 CAS 更新）。
///
/// 高 2 位编码状态（0=Unknown, 1=Healthy, 2=Unhealthy），低 62 位保存连续防抖计数。
pub(crate) struct HealthState(AtomicU64);

impl Default for HealthState {
    fn default() -> Self {
        Self(AtomicU64::new(STATE_UNKNOWN << STATE_SHIFT))
    }
}

impl Clone for HealthState {
    fn clone(&self) -> Self {
        Self(AtomicU64::new(self.0.load(Ordering::Relaxed)))
    }
}

impl HealthState {
    #[inline]
    fn decode(raw: u64) -> (Option<bool>, u64) {
        let state = match raw >> STATE_SHIFT {
            STATE_HEALTHY => Some(true),
            STATE_UNHEALTHY => Some(false),
            _ => None,
        };
        (state, raw & COUNTER_MASK)
    }

    #[inline]
    fn encode(healthy: Option<bool>, counter: u64) -> u64 {
        let bits = match healthy {
            Some(true) => STATE_HEALTHY,
            Some(false) => STATE_UNHEALTHY,
            None => STATE_UNKNOWN,
        };
        (bits << STATE_SHIFT) | (counter & COUNTER_MASK)
    }

    /// 当前实例是否可用于服务流量（Unknown 态默认放行，直到首探定态）。
    #[inline]
    pub fn ready(&self) -> bool {
        let (healthy, _) = Self::decode(self.0.load(Ordering::Relaxed));
        healthy.unwrap_or(true)
    }

    /// 是否已探明为不健康。
    #[inline]
    pub fn known_unhealthy(&self) -> bool {
        let (healthy, _) = Self::decode(self.0.load(Ordering::Relaxed));
        matches!(healthy, Some(false))
    }

    /// 喂入一次探测结果，返回 `true` 表示健康状态发生了翻转。
    pub fn observe_health(&self, success: bool, flip_threshold: usize) -> bool {
        let target = Some(success);
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let (healthy, counter) = Self::decode(cur);
            let threshold = if healthy.is_none() {
                1
            } else {
                flip_threshold.max(1) as u64
            };
            let (next_healthy, next_counter, flipped) = if healthy != target {
                let nc = counter.saturating_add(1);
                if nc >= threshold {
                    (target, 0, true)
                } else {
                    (healthy, nc, false)
                }
            } else {
                (healthy, 0, false)
            };
            let next_raw = Self::encode(next_healthy, next_counter);
            match self
                .0
                .compare_exchange_weak(cur, next_raw, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return flipped,
                Err(actual) => cur = actual,
            }
        }
    }
}

/// 预构建实例的主动探活目标地址映射，避免每轮探测循环重复解析字符串地址。
pub(crate) fn build_health_targets(
    nodes: &[Arc<LbNode>],
    is_tls: bool,
) -> HashMap<String, SocketAddr> {
    let mut map = HashMap::with_capacity(nodes.len());
    for node in nodes {
        let inst = &node.instance;
        let port = inst.effective_port(is_tls);
        match inst.ip.parse::<IpAddr>() {
            Ok(ip) => {
                map.insert(inst.instance_id.clone(), SocketAddr::new(ip, port));
            }
            Err(error) => {
                log::warn!(
                    "健康检查: 实例 [ip={}, port={}] 地址格式错误: {:?}",
                    inst.ip,
                    port,
                    error
                );
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn test_unknown_first_probe_flips_immediately() {
        let s = HealthState::default();
        assert!(s.ready(), "Unknown 应视为 ready(未探明不健康就不拦截)");
        assert!(s.observe_health(false, 3), "Unknown 态首探失败应立即翻转");
        assert!(!s.ready());
        assert!(!s.observe_health(true, 2));
        assert!(s.observe_health(true, 2));
        assert!(s.ready());
    }

    #[test]
    fn test_unknown_first_probe_success_sets_healthy() {
        let s = HealthState::default();
        assert!(s.observe_health(true, 3));
        assert!(s.ready());
        assert!(!s.observe_health(false, 3));
        assert!(!s.observe_health(false, 3));
        assert!(s.observe_health(false, 3));
        assert!(!s.ready());
    }

    #[test]
    fn test_known_state_requires_consecutive_count() {
        let s = HealthState::default();
        assert!(s.observe_health(true, 2));
        assert!(!s.observe_health(false, 3));
        assert!(!s.observe_health(false, 3));
        assert!(!s.observe_health(true, 2));
        assert!(!s.observe_health(false, 3));
        assert!(s.ready());
    }

    #[tokio::test]
    async fn test_default_tcp_probe_success_and_refused() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定监听端口");
        let addr = listener.local_addr().expect("读取监听地址");
        let accept_task = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Tcp,
            interval_secs: 5,
            timeout_ms: 500,
            consecutive_success: 1,
            consecutive_failure: 1,
            path: "/health".to_string(),
            parallel: false,
        };
        let checker = default_probe_factory().build(&cfg, "svc");
        assert!(checker.check(addr).await.is_ok());
        accept_task.abort();

        let unused_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定临时端口");
        let unused_addr = unused_listener.local_addr().expect("读取临时端口");
        drop(unused_listener);
        assert!(
            checker.check(unused_addr).await.is_err(),
            "未监听端口必须探活失败"
        );
    }
}
