use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use galax_model::{HealthCheckConfig, HealthCheckType};
use pingora_http::RequestHeader;
use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};

use crate::node::LbNode;

const DEFAULT_HEALTH_INTERVAL_SECS: u64 = 10;

/// 单个服务的不可变健康检查运行时配置快照，消除多原子字段并发更新的撕裂问题。
#[derive(Clone)]
pub(crate) struct HealthCheckRuntimeConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub parallel: bool,
    /// 主动探测是否按 TLS 协议执行（用于端口 0 回落与探测目标端口判定）
    pub is_tls: bool,
    pub probe_timeout: Duration,
    pub checker: Option<Arc<dyn HealthCheck + Send + Sync>>,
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
    /// 根据领域配置与服务名构建完整原子健康检查配置快照。
    pub fn from_config(
        cfg: Option<&HealthCheckConfig>,
        service_name: &str,
        fallback_sni: Option<&str>,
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
        let checker = build_health_checker(cfg, host_header);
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

/// 预构建实例的健康检查 `Backend` 映射，避免在每轮探测循环中重复格式化地址与构造。
pub(crate) fn build_health_backends(
    nodes: &[Arc<LbNode>],
    is_tls: bool,
    prev: Option<&HashMap<String, Backend>>,
) -> HashMap<String, Backend> {
    let mut map = HashMap::with_capacity(nodes.len());
    for node in nodes {
        let inst = &node.instance;
        let port = inst.effective_port(is_tls);
        let addr = match inst.ip.parse::<std::net::IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, port).to_string(),
            Err(_) => format!("{}:{}", inst.ip, port),
        };
        if let Some(prev_map) = prev
            && let Some(existing) = prev_map.get(&inst.instance_id)
            && existing.addr.to_string() == addr
        {
            map.insert(inst.instance_id.clone(), existing.clone());
            continue;
        }
        match Backend::new(&addr) {
            Ok(b) => {
                map.insert(inst.instance_id.clone(), b);
            }
            Err(e) => {
                log::warn!("健康检查: 实例 [addr={}] 地址格式错误: {:?}", addr, e);
            }
        }
    }
    map
}

fn build_tcp_checker(
    timeout: Duration,
    cfg: &HealthCheckConfig,
) -> Arc<dyn HealthCheck + Send + Sync + 'static> {
    let mut check = TcpHealthCheck::default();
    check.peer_template.options.connection_timeout = Some(timeout);
    check.consecutive_success = cfg.consecutive_success;
    check.consecutive_failure = cfg.consecutive_failure;
    Arc::new(check)
}

/// 根据配置构建 Pingora 的 HealthCheck 实现。
pub(crate) fn build_health_checker(
    cfg: &HealthCheckConfig,
    host_header: &str,
) -> Arc<dyn HealthCheck + Send + Sync + 'static> {
    let timeout = Duration::from_millis(cfg.timeout_ms);

    match cfg.check_type {
        HealthCheckType::Tcp => build_tcp_checker(timeout, cfg),
        HealthCheckType::Http | HealthCheckType::Https => {
            let tls = cfg.check_type == HealthCheckType::Https;
            match RequestHeader::build("GET", cfg.path.as_bytes(), None) {
                Ok(mut req) => {
                    let host_for_check = if let Err(e) = req.append_header("Host", host_header) {
                        log::error!(
                            "健康检查 Host 请求头追加失败 [host='{}']: {:?}，回落使用 'localhost'",
                            host_header,
                            e
                        );
                        let _ = req.append_header("Host", "localhost");
                        "localhost"
                    } else {
                        host_header
                    };
                    let mut check = HttpHealthCheck::new(host_for_check, tls);
                    check.req = req;
                    check.consecutive_success = cfg.consecutive_success;
                    check.consecutive_failure = cfg.consecutive_failure;
                    check.peer_template.options.connection_timeout = Some(timeout);
                    check.peer_template.options.read_timeout = Some(timeout);
                    check.peer_template.options.write_timeout = Some(timeout);
                    Arc::new(check) as Arc<dyn HealthCheck + Send + Sync>
                }
                Err(e) => {
                    log::error!(
                        "构建健康检查请求头失败 [path='{}']: {:?}，回落使用 TCP 健康检查",
                        cfg.path,
                        e
                    );
                    build_tcp_checker(timeout, cfg)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn test_build_health_checker_invalid_service_name_fallback() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health".to_string(),
            parallel: false,
        };
        let checker = build_health_checker(&cfg, "服务_invalid_名称_测试");
        assert_eq!(checker.health_threshold(true), 2);
        assert_eq!(checker.health_threshold(false), 3);
    }

    #[test]
    fn test_build_health_checker_invalid_path_fallback() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health\r\n".to_string(),
            parallel: false,
        };
        let checker = build_health_checker(&cfg, "my-service");
        assert_eq!(checker.health_threshold(true), 2);
        assert_eq!(checker.health_threshold(false), 3);
    }
}
