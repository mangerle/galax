use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::HealthCheck;

use crate::compiled::CompiledBackendSet;
use crate::health_check::HealthState;
use crate::node::LbNode;

use super::ServiceLoadBalancer;

pub(super) const PASSIVE_FAILURE_THRESHOLD: u32 = 5;
const PASSIVE_EJECT_DURATION: Duration = Duration::from_secs(15);

/// 返回进程单调基准时间点（毫秒级原子门控用，避免每请求持锁比较 `Instant`）。
fn monotonic_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// 将 `Instant` 转为相对基准时间点的正毫秒数（最小为 1，保留 0 表示“无到期任务”）。
#[inline]
fn instant_to_epoch_ms(ts: Instant) -> u64 {
    let base = monotonic_epoch();
    let ms = ts.saturating_duration_since(base).as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX).max(1)
}

#[inline]
fn monotonic_now_ms() -> u64 {
    instant_to_epoch_ms(Instant::now())
}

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

    /// 在持有 `passive_states` 锁的前提下同步更新无锁快路径门控（追踪节点快照与最早到期毫秒）。
    pub(super) fn sync_passive_fast_gate(&self, states: &HashMap<String, PassiveOutlierState>) {
        if states.is_empty() {
            self.passive_tracked_ids.store(Arc::new(Box::new([])));
            self.next_passive_expiry_ms.store(0, Ordering::Release);
            self.has_passive_outliers.store(false, Ordering::Release);
            return;
        }
        let ids: Box<[Box<str>]> = states.keys().map(|id| id.as_str().into()).collect();
        let next_expiry = states
            .values()
            .filter_map(|st| st.ejected_until)
            .min()
            .map(instant_to_epoch_ms)
            .unwrap_or(0);
        self.passive_tracked_ids.store(Arc::new(ids));
        self.next_passive_expiry_ms
            .store(next_expiry, Ordering::Release);
        self.has_passive_outliers.store(true, Ordering::Release);
    }

    /// 记录一次上游请求的被动健康检查结果（Outlier Detection）。
    ///
    /// # 设计原理（Why）
    /// 1. 正常无异常时仅执行 1 次 Relaxed 原子读，零锁零时钟；
    /// 2. 即使个别节点处于失败计数或 15 秒摘除期，健康节点的成功请求也仅读取无锁的
    ///    `next_passive_expiry_ms` 与极短 `passive_tracked_ids` 快照即可直接返回，
    ///    彻底消除“单节点偶发 5xx 导致全服务 200k QPS 撞进全局 Mutex”的锁雪崩；
    /// 3. 仅在失败、异常节点首次恢复或摘除冷却期满瞬间进入 `passive_states` 慢路径。
    pub fn record_passive_outcome(&self, instance_id: &str, success: bool) {
        if success {
            if !self.has_passive_outliers.load(Ordering::Relaxed) {
                return;
            }
            let next_expiry = self.next_passive_expiry_ms.load(Ordering::Acquire);
            let expiry_due = next_expiry != 0 && monotonic_now_ms() >= next_expiry;
            if !expiry_due {
                let tracked = self.passive_tracked_ids.load();
                if !tracked.iter().any(|id| id.as_ref() == instance_id) {
                    return;
                }
            }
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
            }
            self.sync_passive_fast_gate(&states);
        }

        if need_rebuild {
            let _write_guard = self.write_lock.lock();
            let latest = self.all_nodes.load();
            let policy = self.compiled.load().policy;
            let healthy_nodes = self.filter_healthy_nodes(&latest);
            self.compiled.store(Arc::new(CompiledBackendSet::compile(
                healthy_nodes.clone(),
                policy,
            )));
            self.refresh_policy_views(&healthy_nodes);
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
            self.sync_passive_fast_gate(&states);
            if states.is_empty() {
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
