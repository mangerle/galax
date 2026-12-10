use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::HealthCheck;

use crate::compiled::CompiledBackendSet;
use crate::health_check::HealthState;
use crate::node::LbNode;

use super::ServiceLoadBalancer;

pub(super) const PASSIVE_FAILURE_THRESHOLD: u32 = 5;
const PASSIVE_EJECT_DURATION: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct PassiveOutlierState {
    pub(super) consecutive_failures: u32,
    pub(super) ejected_until: Option<Instant>,
}

impl ServiceLoadBalancer {
    pub(super) async fn probe_sequential(
        &self,
        nodes: &[Arc<LbNode>],
        checker: &(dyn HealthCheck + Send + Sync),
        health_map: &HashMap<String, Arc<HealthState>>,
        backends: &HashMap<String, Backend>,
        default_port: u16,
        probe_timeout: Duration,
    ) -> bool {
        let mut changed = false;
        for node in nodes {
            let state = health_map
                .get(&node.instance.instance_id)
                .map(|s| s.as_ref());
            let backend = backends.get(&node.instance.instance_id);
            if check_one_node(
                node,
                checker,
                state,
                backend,
                default_port,
                probe_timeout,
                &self.metrics,
            )
            .await
            {
                changed = true;
            }
        }
        changed
    }

    pub(super) async fn probe_parallel(
        &self,
        nodes: &[Arc<LbNode>],
        checker: &(dyn HealthCheck + Send + Sync),
        health_map: &HashMap<String, Arc<HealthState>>,
        backends: &HashMap<String, Backend>,
        default_port: u16,
        probe_timeout: Duration,
    ) -> bool {
        if tokio::runtime::Handle::try_current().is_err() {
            return self
                .probe_sequential(
                    nodes,
                    checker,
                    health_map,
                    backends,
                    default_port,
                    probe_timeout,
                )
                .await;
        }
        use futures::stream::{StreamExt, iter};
        let futures: Vec<_> = nodes
            .iter()
            .map(|node| {
                let node_c = node.clone();
                let state_c = health_map.get(&node.instance.instance_id).cloned();
                let backend_c = backends.get(&node.instance.instance_id).cloned();
                async move {
                    check_one_node(
                        &node_c,
                        checker,
                        state_c.as_deref(),
                        backend_c.as_ref(),
                        default_port,
                        probe_timeout,
                        &self.metrics,
                    )
                    .await
                }
            })
            .collect();
        let results: Vec<bool> = iter(futures).buffer_unordered(64).collect().await;
        results.into_iter().any(|c| c)
    }

    /// 记录一次上游请求的被动健康检查结果（Outlier Detection）。
    ///
    /// 成功路径在无被动摘除记录时仅执行 1 次 Relaxed 原子读，零锁开销；
    /// 连续失败达到阈值时将节点短暂摘除（受全灭 Fail-Open 保护，不会摘除最后一个可用节点）。
    pub fn record_passive_outcome(&self, instance_id: &str, success: bool) {
        if success && !self.has_passive_outliers.load(Ordering::Relaxed) {
            return;
        }

        let now = Instant::now();
        let mut need_rebuild = false;
        {
            let mut states = self.passive_states.lock();
            if success {
                if let Some(st) = states.get_mut(instance_id) {
                    let was_ejected = st.ejected_until.is_some();
                    st.consecutive_failures = 0;
                    st.ejected_until = None;
                    if was_ejected {
                        need_rebuild = true;
                    }
                }
                states.retain(|_, st| {
                    if st.ejected_until.is_some_and(|t| now >= t) {
                        st.ejected_until = None;
                        need_rebuild = true;
                    }
                    st.consecutive_failures > 0 || st.ejected_until.is_some()
                });
                if states.is_empty() {
                    self.has_passive_outliers.store(false, Ordering::Release);
                }
            } else {
                {
                    let entry = states.entry(instance_id.to_string()).or_default();
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    if entry.consecutive_failures >= PASSIVE_FAILURE_THRESHOLD
                        && entry.ejected_until.is_none_or(|t| now >= t)
                    {
                        entry.ejected_until = Some(now + PASSIVE_EJECT_DURATION);
                        entry.consecutive_failures = 0;
                        need_rebuild = true;
                        log::warn!(
                            "被动健康检查: 服务 [{}] 实例 [{}] 连续失败 {} 次，临时摘除 {}s",
                            self.service_name,
                            instance_id,
                            PASSIVE_FAILURE_THRESHOLD,
                            PASSIVE_EJECT_DURATION.as_secs()
                        );
                    }
                }
                states.retain(|id, st| {
                    if id != instance_id && st.ejected_until.is_some_and(|t| now >= t) {
                        st.ejected_until = None;
                        need_rebuild = true;
                    }
                    id == instance_id || st.consecutive_failures > 0 || st.ejected_until.is_some()
                });
                self.has_passive_outliers.store(true, Ordering::Release);
            }
        }

        if need_rebuild {
            let _write_guard = self.write_lock.lock();
            let latest = self.all_nodes.load();
            let policy = self.compiled.load().policy;
            let healthy_nodes = self.filter_healthy_nodes(&latest);
            self.compiled
                .store(Arc::new(CompiledBackendSet::compile(healthy_nodes, policy)));
        }
    }

    pub(super) fn filter_healthy_nodes(&self, nodes: &[Arc<LbNode>]) -> Vec<Arc<LbNode>> {
        if nodes.is_empty() {
            return Vec::new();
        }
        let map = self.health_map.load();
        let hc_enabled = self.hc_config.load().enabled;
        let has_passive = self.has_passive_outliers.load(Ordering::Acquire);
        let passive_ejected: HashSet<String> = if has_passive {
            let now = Instant::now();
            let mut states = self.passive_states.lock();
            states.retain(|_, st| {
                st.consecutive_failures > 0 || st.ejected_until.is_some_and(|t| t > now)
            });
            if states.is_empty() {
                self.has_passive_outliers.store(false, Ordering::Release);
                HashSet::new()
            } else {
                let mut ejected = HashSet::with_capacity(states.len());
                for (id, state) in states.iter() {
                    if state.ejected_until.is_some_and(|until| now < until) {
                        ejected.insert(id.clone());
                    }
                }
                ejected
            }
        } else {
            HashSet::new()
        };

        // 1. 主动健康检查严格过滤（全灭时返回空集 -> 503，符合主动探活契约）
        let active_healthy: Vec<Arc<LbNode>> = nodes
            .iter()
            .filter(|n| {
                !hc_enabled
                    || map
                        .get(&n.instance.instance_id)
                        .map(|h| h.ready())
                        .unwrap_or(true)
            })
            .cloned()
            .collect();

        if active_healthy.is_empty() || passive_ejected.is_empty() {
            return active_healthy;
        }

        // 2. 被动摘除带全灭保护（Fail-Open）：仅当剩余节点非空时才执行被动摘除，防止瞬时抖动导致雪崩
        let after_passive: Vec<Arc<LbNode>> = active_healthy
            .iter()
            .filter(|n| !passive_ejected.contains(&n.instance.instance_id))
            .cloned()
            .collect();

        if after_passive.is_empty() {
            log::warn!(
                "被动健康检查全灭保护（Fail-Open）: 服务 [{}] 全部 {} 个活跃实例均触发被动摘除，回退放行以避免雪崩",
                self.service_name,
                active_healthy.len()
            );
            return active_healthy;
        }
        after_passive
    }
}

async fn check_one_node(
    node: &Arc<LbNode>,
    checker: &(dyn HealthCheck + Send + Sync),
    state: Option<&HealthState>,
    prebuild_backend: Option<&Backend>,
    default_port: u16,
    probe_timeout: Duration,
    metrics: &crate::metrics::LoadBalancerMetrics,
) -> bool {
    let port = node.instance.effective_port(default_port == 443);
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
