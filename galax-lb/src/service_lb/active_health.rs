use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use futures::stream::{StreamExt, iter};
use galax_model::{HealthCheckConfig, HealthCheckType};
use parking_lot::Mutex;
use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::HealthCheck;

use crate::health_check::{HealthCheckRuntimeConfig, HealthState, build_health_backends};
use crate::metrics::LoadBalancerMetrics;
use crate::node::LbNode;

/// 主动健康检查执行槽位守卫：持有期间阻止同服务并发探测，析构自动释放。
pub(crate) struct HealthCheckSlotGuard<'a> {
    in_progress: &'a AtomicBool,
}

impl Drop for HealthCheckSlotGuard<'_> {
    fn drop(&mut self) {
        self.in_progress.store(false, Ordering::Release);
    }
}

/// 主动健康检查不可变运行态快照。
///
/// 将探针配置、实例状态表与预构建探测后端打包为同一发布单元，读路径一次加载即可获得
/// 版本一致的组合，避免多次独立 `ArcSwap` 更新之间出现配置与状态表错配。
struct ActiveHealthState {
    config: HealthCheckRuntimeConfig,
    health_map: HashMap<String, Arc<HealthState>>,
    backends: HashMap<String, Backend>,
}

/// 主动健康检查跟踪器：管理探针配置、节点状态表、调度槽位并发控制及并行/串行探活执行。
pub(super) struct ActiveHealthTracker {
    state: ArcSwap<ActiveHealthState>,
    last_check_at: Mutex<Option<Instant>>,
    check_in_progress: AtomicBool,
}

impl ActiveHealthTracker {
    /// 构建主动健康检查跟踪器并初始化节点状态与探测后端表。
    pub(super) fn new(
        service_name: &str,
        nodes: &[Arc<LbNode>],
        health_check_cfg: Option<&HealthCheckConfig>,
    ) -> Self {
        let fallback_sni = nodes.iter().find_map(|n| n.instance.sni_host.as_deref());
        let hc_runtime =
            HealthCheckRuntimeConfig::from_config(health_check_cfg, service_name, fallback_sni);

        let (health_map, backends) = if hc_runtime.enabled {
            build_initial_maps(nodes, hc_runtime.is_tls, None, None)
        } else {
            (HashMap::new(), HashMap::new())
        };

        Self {
            state: ArcSwap::new(Arc::new(ActiveHealthState {
                config: hc_runtime,
                health_map,
                backends,
            })),
            last_check_at: Mutex::new(None),
            check_in_progress: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(super) fn is_enabled(&self) -> bool {
        self.state.load().config.enabled
    }

    /// 测试辅助：返回当前运行配置快照副本。
    #[cfg(test)]
    pub(super) fn runtime_config(&self) -> HealthCheckRuntimeConfig {
        self.state.load().config.clone()
    }

    /// 实例快照更新后同步探针 Host/SNI、状态表与后端探测目标。
    pub(super) fn sync_on_instances_changed(&self, service_name: &str, nodes: &[Arc<LbNode>]) {
        let current = self.state.load_full();
        if !current.config.enabled {
            return;
        }

        // 初始冷启动（如 DNS 解析暂未就绪导致实例列表为空）时探针可能先以 service_name 构建了 Host 头；
        // 一旦后续快照带来带 sni_host 的实例，立即重建主动健康检查器使 HTTP/HTTPS 探针 Host/SNI 生效。
        let mut rebuilt_hc = false;
        let mut hc_cfg = current.config.clone();
        if !hc_cfg.used_sni
            && let Some(raw_cfg) = hc_cfg.raw_config.as_ref()
            && matches!(
                raw_cfg.check_type,
                HealthCheckType::Http | HealthCheckType::Https
            )
            && let Some(sni) = nodes.iter().find_map(|n| n.instance.sni_host.as_deref())
        {
            let old_host = hc_cfg.probe_host.clone();
            hc_cfg = HealthCheckRuntimeConfig::from_config(Some(raw_cfg), service_name, Some(sni));
            rebuilt_hc = true;
            log::info!(
                "服务 [{}] 首次获取到 SNI 主机名 [{}]，已刷新主动健康检查探针 Host 头（原={}）",
                service_name,
                sni,
                old_host
            );
        }

        let prev_backends = if rebuilt_hc {
            None
        } else {
            Some(&current.backends)
        };
        let (new_health, new_backends) = build_initial_maps(
            nodes,
            hc_cfg.is_tls,
            Some(&current.health_map),
            prev_backends,
        );
        self.state.store(Arc::new(ActiveHealthState {
            config: hc_cfg,
            health_map: new_health,
            backends: new_backends,
        }));
    }

    /// 热更新主动健康检查配置。
    pub(super) fn reconfigure(
        &self,
        service_name: &str,
        all_nodes: &[Arc<LbNode>],
        config: Option<&HealthCheckConfig>,
    ) {
        match config {
            Some(cfg) => {
                let fallback_sni = all_nodes
                    .iter()
                    .find_map(|n| n.instance.sni_host.as_deref());
                let hc_runtime =
                    HealthCheckRuntimeConfig::from_config(Some(cfg), service_name, fallback_sni);
                let current = self.state.load();
                let (new_health, new_backends) = build_initial_maps(
                    all_nodes,
                    hc_runtime.is_tls,
                    Some(&current.health_map),
                    None,
                );
                drop(current);
                *self.last_check_at.lock() = None;
                self.state.store(Arc::new(ActiveHealthState {
                    config: hc_runtime,
                    health_map: new_health,
                    backends: new_backends,
                }));
                log::info!(
                    "服务 [{}] 的健康检查配置已热更新（类型={}，间隔={}s）",
                    service_name,
                    cfg.check_type,
                    cfg.interval_secs
                );
            }
            None => {
                // 禁用时同步清空实例健康状态与调度进度，避免重新启用时继承陈旧状态
                *self.last_check_at.lock() = None;
                self.state.store(Arc::new(ActiveHealthState {
                    config: HealthCheckRuntimeConfig::default(),
                    health_map: HashMap::new(),
                    backends: HashMap::new(),
                }));
                log::info!("服务 [{}] 的健康检查已禁用", service_name);
            }
        }
    }

    /// 判断给定健康检查配置与当前运行配置是否一致，供上层跳过重复重建。
    pub(super) fn is_config_unchanged(&self, config: Option<&HealthCheckConfig>) -> bool {
        let current = self.state.load();
        match (current.config.raw_config.as_ref(), config) {
            (None, None) => true,
            (Some(current_cfg), Some(new_cfg)) => current_cfg == new_cfg,
            _ => false,
        }
    }

    /// 无锁前置门控：检查健康检查是否启用、间隔是否到期并抢占执行槽位。
    ///
    /// 返回的守卫在析构时释放并发槽位；调用方必须将其持有至探测 future 结束（含取消场景），
    /// 避免排队前抢占导致未执行探测的服务永久停留在进行中状态。
    pub(super) fn try_acquire_slot(&self, now: Instant) -> Option<HealthCheckSlotGuard<'_>> {
        let state = self.state.load();
        let hc_cfg = &state.config;
        if !hc_cfg.enabled || hc_cfg.checker.is_none() {
            return None;
        }
        {
            let last_guard = self.last_check_at.lock();
            if let Some(last) = *last_guard
                && now.duration_since(last) < hc_cfg.interval
            {
                return None;
            }
        }
        if self
            .check_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        // 二次检查间隔防止并发抢占与更新间隔竞态
        let mut last_guard = self.last_check_at.lock();
        if let Some(last) = *last_guard
            && now.duration_since(last) < hc_cfg.interval
        {
            self.check_in_progress.store(false, Ordering::Release);
            return None;
        }
        *last_guard = Some(now);
        Some(HealthCheckSlotGuard {
            in_progress: &self.check_in_progress,
        })
    }

    /// 在已持有槽位守卫的前提下执行探测，返回是否存在健康状态变化。
    pub(super) async fn run_probe_acquired(
        &self,
        nodes: &[Arc<LbNode>],
        metrics: &LoadBalancerMetrics,
    ) -> bool {
        let state = self.state.load_full();
        let Some(checker) = state.config.checker.as_ref() else {
            return false;
        };
        let is_tls = state.config.is_tls;
        let probe_timeout = state.config.probe_timeout;

        if state.config.parallel && tokio::runtime::Handle::try_current().is_ok() {
            let futures: Vec<_> = nodes
                .iter()
                .map(|node| {
                    let node_c = node.clone();
                    let state_c = state.health_map.get(&node.instance.instance_id).cloned();
                    let backend_c = state.backends.get(&node.instance.instance_id).cloned();
                    async move {
                        check_one_node(
                            &node_c,
                            checker.as_ref(),
                            state_c.as_deref(),
                            backend_c.as_ref(),
                            is_tls,
                            probe_timeout,
                            metrics,
                        )
                        .await
                    }
                })
                .collect();
            let results: Vec<bool> = iter(futures).buffer_unordered(64).collect().await;
            results.into_iter().any(|c| c)
        } else {
            let mut changed = false;
            for node in nodes {
                let probe_state = state
                    .health_map
                    .get(&node.instance.instance_id)
                    .map(|s| s.as_ref());
                let backend = state.backends.get(&node.instance.instance_id);
                if check_one_node(
                    node,
                    checker.as_ref(),
                    probe_state,
                    backend,
                    is_tls,
                    probe_timeout,
                    metrics,
                )
                .await
                {
                    changed = true;
                }
            }
            changed
        }
    }

    /// 按主动健康检查结果严格过滤健康实例（全灭时返回空集）。
    pub(super) fn filter_healthy(&self, nodes: &[Arc<LbNode>]) -> Vec<Arc<LbNode>> {
        if nodes.is_empty() {
            return Vec::new();
        }
        let state = self.state.load();
        let hc_enabled = state.config.enabled;
        nodes
            .iter()
            .filter(|n| {
                !hc_enabled
                    || state
                        .health_map
                        .get(&n.instance.instance_id)
                        .map(|h| h.ready())
                        .unwrap_or(true)
            })
            .cloned()
            .collect()
    }
}

fn build_initial_maps(
    nodes: &[Arc<LbNode>],
    is_tls: bool,
    old_health: Option<&HashMap<String, Arc<HealthState>>>,
    prev_backends: Option<&HashMap<String, Backend>>,
) -> (HashMap<String, Arc<HealthState>>, HashMap<String, Backend>) {
    let mut new_health = HashMap::with_capacity(nodes.len());
    for node in nodes {
        let id = &node.instance.instance_id;
        let st = old_health
            .and_then(|old| old.get(id).cloned())
            .unwrap_or_default();
        new_health.insert(id.clone(), st);
    }
    let backends = build_health_backends(nodes, is_tls, prev_backends);
    (new_health, backends)
}

async fn check_one_node(
    node: &Arc<LbNode>,
    checker: &(dyn HealthCheck + Send + Sync),
    state: Option<&HealthState>,
    prebuild_backend: Option<&Backend>,
    is_tls: bool,
    probe_timeout: Duration,
    metrics: &LoadBalancerMetrics,
) -> bool {
    let port = node.instance.effective_port(is_tls);
    let backend = match prebuild_backend {
        Some(b) => b,
        None => {
            if let Some(h) = state
                && h.observe_health(false, checker.health_threshold(false))
            {
                metrics.hc_failures.inc();
                log::warn!(
                    "健康检查: 实例 [{}:{}] 地址格式错误,已标记不健康",
                    node.instance.ip,
                    port
                );
                return true;
            }
            return false;
        }
    };

    let errored = match tokio::time::timeout(probe_timeout, checker.check(backend)).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(format!("健康检查探测超时({:?})", probe_timeout)),
    };

    if let Some(h) = state {
        let was_known_unhealthy = h.known_unhealthy();
        let threshold = checker.health_threshold(errored.is_none());
        if h.observe_health(errored.is_none(), threshold) {
            let summary = format!(
                "{}:{} (instance_id={})",
                node.instance.ip, port, node.instance.instance_id
            );
            if let Some(e) = errored {
                metrics.hc_failures.inc();
                log::warn!("健康检查: 实例 [{}] 变更状态为不健康: {}", summary, e);
            } else if was_known_unhealthy {
                metrics.hc_recoveries.inc();
                log::info!("健康检查: 实例 [{}] 恢复健康", summary);
            } else {
                log::info!("健康检查: 实例 [{}] 首次探明健康", summary);
            }
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::{HealthCheckType, ServiceInstance};

    fn tracker_with_tcp_check() -> ActiveHealthTracker {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Tcp,
            path: "/health".to_string(),
            interval_secs: 10,
            timeout_ms: 100,
            consecutive_success: 2,
            consecutive_failure: 2,
            parallel: false,
        };
        ActiveHealthTracker::new("svc", &[], Some(&cfg))
    }

    #[test]
    fn test_slot_guard_blocks_concurrent_probe_and_releases_on_drop() {
        let tracker = tracker_with_tcp_check();
        let now = Instant::now();
        let slot = tracker.try_acquire_slot(now).expect("首次应抢占成功");
        assert!(
            tracker
                .try_acquire_slot(now + Duration::from_secs(20))
                .is_none(),
            "探测执行期间必须阻止同服务并发抢占"
        );
        drop(slot);
        assert!(
            tracker
                .try_acquire_slot(now + Duration::from_secs(20))
                .is_some(),
            "守卫析构后必须释放并发槽位"
        );
    }

    #[test]
    fn test_slot_respects_interval_after_release() {
        let tracker = tracker_with_tcp_check();
        let now = Instant::now();
        let slot = tracker.try_acquire_slot(now).expect("首次应抢占成功");
        drop(slot);
        assert!(
            tracker
                .try_acquire_slot(now + Duration::from_secs(5))
                .is_none(),
            "未到检查间隔不得再次抢占"
        );
        assert!(
            tracker
                .try_acquire_slot(now + Duration::from_secs(10))
                .is_some(),
            "到达检查间隔后应允许再次抢占"
        );
    }

    fn test_node(id: &str) -> Arc<LbNode> {
        Arc::new(LbNode::new(Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        })))
    }

    #[test]
    fn test_disable_clears_health_state_before_reenable() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Tcp,
            path: "/health".to_string(),
            interval_secs: 10,
            timeout_ms: 100,
            consecutive_success: 2,
            consecutive_failure: 2,
            parallel: false,
        };
        let nodes = vec![test_node("a")];
        let tracker = ActiveHealthTracker::new("svc", &nodes, Some(&cfg));
        let old_state = tracker
            .state
            .load()
            .health_map
            .get("a")
            .cloned()
            .expect("启用时应为实例建立健康状态");
        assert!(old_state.observe_health(false, 2));
        assert!(!old_state.ready());

        tracker.reconfigure("svc", &nodes, None);
        assert!(!tracker.is_enabled());
        assert!(
            tracker.state.load().health_map.is_empty(),
            "禁用后必须清空陈旧实例健康状态"
        );

        tracker.reconfigure("svc", &nodes, Some(&cfg));
        let fresh_state = tracker
            .state
            .load()
            .health_map
            .get("a")
            .cloned()
            .expect("重新启用应重新建立状态");
        assert!(fresh_state.ready(), "重新启用不得继承禁用前的不健康状态");
    }

    #[test]
    fn test_health_config_unchanged_detection() {
        let cfg = HealthCheckConfig {
            check_type: HealthCheckType::Tcp,
            path: "/health".to_string(),
            interval_secs: 10,
            timeout_ms: 100,
            consecutive_success: 2,
            consecutive_failure: 2,
            parallel: false,
        };
        let tracker = ActiveHealthTracker::new("svc", &[], Some(&cfg));
        assert!(tracker.is_config_unchanged(Some(&cfg)));
        assert!(!tracker.is_config_unchanged(None));
        let mut changed = cfg.clone();
        changed.interval_secs = 20;
        assert!(!tracker.is_config_unchanged(Some(&changed)));

        tracker.reconfigure("svc", &[], None);
        assert!(tracker.is_config_unchanged(None));
        assert!(!tracker.is_config_unchanged(Some(&cfg)));
    }
}
