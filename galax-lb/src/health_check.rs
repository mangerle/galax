use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use galax_common::{HealthCheckConfig, HealthCheckType, ServiceInstance};
use pingora_http::RequestHeader;
use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};

const DEFAULT_HEALTH_INTERVAL_SECS: u64 = 10;

/// 单个服务的不可变健康检查运行时配置快照，消除多原子字段并发更新的撕裂问题。
#[derive(Clone)]
pub(crate) struct HealthCheckRuntimeConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub parallel: bool,
    pub default_port: u16,
    pub probe_timeout: Duration,
    pub checker: Option<Arc<dyn HealthCheck + Send + Sync>>,
}

impl Default for HealthCheckRuntimeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: Duration::from_secs(DEFAULT_HEALTH_INTERVAL_SECS),
            parallel: false,
            default_port: 80,
            probe_timeout: Duration::from_secs(3),
            checker: None,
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
        let default_port = if cfg.check_type == HealthCheckType::Https {
            443
        } else {
            80
        };
        // 为单次异步探测追加总超时保护（覆盖 DNS/写超时/挂死场景）
        let probe_timeout = Duration::from_millis(cfg.timeout_ms.max(100))
            .saturating_add(Duration::from_millis(500));
        let host_header = fallback_sni.unwrap_or(service_name);
        let checker = build_health_checker(cfg, host_header);
        Self {
            enabled: true,
            interval: Duration::from_secs(cfg.interval_secs.max(1)),
            parallel: cfg.parallel,
            default_port,
            probe_timeout,
            checker: Some(checker),
        }
    }
}

/// 单实例健康状态机, 与 Pingora 的 `Health` 等价。
///
/// 内部包含:
/// - `healthy`: 当前健康状态, `None` 表示 Unknown(未知/未探测)
/// - `consecutive_counter`: 连续成功/失败计数, 用于防抖
pub(crate) struct HealthState(ArcSwap<HealthInner>);

#[derive(Clone, Default)]
struct HealthInner {
    /// `Some(true)` 健康 / `Some(false)` 不健康 / `None` Unknown(未知,首探即定状态)。
    healthy: Option<bool>,
    consecutive_counter: usize,
}

impl Default for HealthState {
    fn default() -> Self {
        Self(ArcSwap::new(Arc::new(HealthInner::default())))
    }
}

impl Clone for HealthState {
    fn clone(&self) -> Self {
        let inner = self.0.load_full();
        Self(ArcSwap::new(inner))
    }
}

impl HealthState {
    /// 当前实例是否可用于服务流量（Unknown 态默认放行，直到首探定态）。
    pub fn ready(&self) -> bool {
        self.0.load().healthy.unwrap_or(true)
    }

    /// 是否已探明为不健康。
    pub fn known_unhealthy(&self) -> bool {
        matches!(self.0.load().healthy, Some(false))
    }

    /// 喂入一次探测结果，返回 `true` 表示健康状态发生了翻转。
    pub fn observe_health(&self, success: bool, flip_threshold: usize) -> bool {
        let mut flipped = false;
        let target = Some(success);
        self.0.rcu(|h| {
            flipped = false;
            let threshold = if h.healthy.is_none() {
                1
            } else {
                flip_threshold
            };
            let mut new_h = (**h).clone();
            if h.healthy != target {
                new_h.consecutive_counter += 1;
                if new_h.consecutive_counter >= threshold {
                    new_h.healthy = target;
                    new_h.consecutive_counter = 0;
                    flipped = true;
                }
            } else if h.consecutive_counter > 0 {
                new_h.consecutive_counter = 0;
            }
            Arc::new(new_h)
        });
        flipped
    }
}

/// 预构建实例的健康检查 `Backend` 映射，避免在每轮探测循环中重复格式化地址与构造。
pub(crate) fn build_health_backends(
    instances: &[Arc<ServiceInstance>],
    default_port: u16,
    prev: Option<&HashMap<String, Backend>>,
) -> HashMap<String, Backend> {
    let is_https = default_port == 443;
    let mut map = HashMap::with_capacity(instances.len());
    for inst in instances {
        let port = inst.effective_port(is_https);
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
