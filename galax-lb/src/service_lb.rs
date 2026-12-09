use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use galax_common::{HealthCheckConfig, LbPolicy, ServiceInstance};
use parking_lot::Mutex;
use pingora_load_balancing::Backend;
use pingora_load_balancing::health_check::HealthCheck;

use crate::compiled::CompiledBackendSet;
use crate::health_check::{HealthCheckRuntimeConfig, HealthState, build_health_backends};
use crate::node::LbNode;

/// 单个服务的负载均衡器容器。
///
/// 热路径通过 `compiled: ArcSwap<CompiledBackendSet>` 单次无锁加载完成选点与连接追踪判定，
/// 冷路径在 `write_lock` 串行保护下以不可变快照整体替换，消除并发读写撕裂与热路径锁竞争。
pub struct ServiceLoadBalancer {
    service_name: String,
    all_nodes: ArcSwap<Vec<Arc<LbNode>>>,
    /// 热路径唯一读取的编译期后端快照（健康节点切片 + 预编译选择器 + track_conns）。
    compiled: ArcSwap<CompiledBackendSet>,
    /// 单一健康检查运行时配置快照，消除多原子字段并发更新的配置撕裂。
    hc_config: ArcSwap<HealthCheckRuntimeConfig>,
    health_map: ArcSwap<HashMap<String, Arc<HealthState>>>,
    health_backends: ArcSwap<HashMap<String, Backend>>,
    last_health_check_at: Mutex<Option<Instant>>,
    check_in_progress: AtomicBool,
    write_lock: Mutex<()>,
}

impl ServiceLoadBalancer {
    /// 构造单个服务的负载均衡器。
    pub fn new(
        service_name: String,
        initial_instances: Vec<ServiceInstance>,
        policy: LbPolicy,
        health_check_cfg: Option<&HealthCheckConfig>,
    ) -> Self {
        let nodes: Vec<Arc<LbNode>> = initial_instances
            .into_iter()
            .map(|inst| Arc::new(LbNode::new(Arc::new(inst))))
            .collect();
        let fallback_sni = nodes.first().and_then(|n| n.instance.sni_host.as_deref());
        let hc_runtime =
            HealthCheckRuntimeConfig::from_config(health_check_cfg, &service_name, fallback_sni);

        let mut health_map = HashMap::new();
        let mut backends = HashMap::new();
        if hc_runtime.enabled {
            let inst_refs: Vec<Arc<ServiceInstance>> =
                nodes.iter().map(|n| n.instance.clone()).collect();
            for inst in &inst_refs {
                health_map.insert(inst.instance_id.clone(), Arc::new(HealthState::default()));
            }
            backends = build_health_backends(&inst_refs, hc_runtime.default_port, None);
        }

        let compiled = CompiledBackendSet::compile(nodes.clone(), policy);
        Self {
            service_name,
            all_nodes: ArcSwap::new(Arc::new(nodes)),
            compiled: ArcSwap::new(Arc::new(compiled)),
            hc_config: ArcSwap::new(Arc::new(hc_runtime)),
            health_map: ArcSwap::new(Arc::new(health_map)),
            health_backends: ArcSwap::new(Arc::new(backends)),
            last_health_check_at: Mutex::new(None),
            check_in_progress: AtomicBool::new(false),
            write_lock: Mutex::new(()),
        }
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    pub fn policy(&self) -> LbPolicy {
        self.compiled.load().policy
    }

    pub fn needs_conn_tracking(&self) -> bool {
        self.compiled.load().track_conns
    }

    /// 热路径主选点：仅执行 1 次 `ArcSwap::load()` 获取完整编译快照并选点。
    #[inline]
    pub fn select_primary(&self, key: Option<&[u8]>) -> Option<(Arc<LbNode>, bool)> {
        let compiled = self.compiled.load();
        let node = compiled.choose(key)?;
        Some((node, compiled.track_conns))
    }

    /// 获取当前已编译的健康后端集合（供插件过滤/重试排除后调用 `choose_subset`）。
    #[inline]
    pub fn healthy_nodes(&self) -> Arc<CompiledBackendSet> {
        self.compiled.load_full()
    }

    /// 返回当前全量实例快照（供控制台只读查询）。
    pub fn all_instances(&self) -> Vec<Arc<ServiceInstance>> {
        self.all_nodes
            .load()
            .iter()
            .map(|n| n.instance.clone())
            .collect()
    }

    /// 返回当前健康实例快照（供控制台与过渡期插件接口读取）。
    pub fn healthy_instances(&self) -> Vec<Arc<ServiceInstance>> {
        self.compiled
            .load()
            .nodes
            .iter()
            .map(|n| n.instance.clone())
            .collect()
    }

    /// 零拷贝增量更新服务实例快照：未变更节点直接复用 `Arc<LbNode>`，保留连接计数与预解析 IP。
    pub fn update_instances_snapshot(&self, new_instances: &[Arc<ServiceInstance>]) {
        let _write_guard = self.write_lock.lock();
        let old_nodes = self.all_nodes.load();

        if old_nodes.len() == new_instances.len()
            && old_nodes
                .iter()
                .zip(new_instances.iter())
                .all(|(old_n, new_i)| old_n.instance.as_ref() == new_i.as_ref())
        {
            return;
        }

        let old_by_id: HashMap<&str, &Arc<LbNode>> = old_nodes
            .iter()
            .map(|n| (n.instance.instance_id.as_str(), n))
            .collect();

        let mut next_nodes = Vec::with_capacity(new_instances.len());
        for new_inst in new_instances {
            if let Some(old_node) = old_by_id.get(new_inst.instance_id.as_str()) {
                if old_node.instance.as_ref() == new_inst.as_ref() {
                    next_nodes.push((*old_node).clone());
                } else {
                    next_nodes.push(Arc::new(LbNode::with_active_conns(
                        new_inst.clone(),
                        old_node.active_conns(),
                    )));
                }
            } else {
                next_nodes.push(Arc::new(LbNode::new(new_inst.clone())));
            }
        }

        let hc_cfg = self.hc_config.load_full();
        let healthy_nodes = if hc_cfg.enabled {
            let old_health = self.health_map.load();
            let mut new_health = HashMap::with_capacity(next_nodes.len());
            for node in &next_nodes {
                let id = &node.instance.instance_id;
                let st = old_health.get(id).cloned().unwrap_or_default();
                new_health.insert(id.clone(), st);
            }
            let inst_refs: Vec<Arc<ServiceInstance>> =
                next_nodes.iter().map(|n| n.instance.clone()).collect();
            let prev_backends = self.health_backends.load();
            let new_backends =
                build_health_backends(&inst_refs, hc_cfg.default_port, Some(&prev_backends));
            self.health_map.store(Arc::new(new_health));
            self.health_backends.store(Arc::new(new_backends));
            self.filter_healthy_nodes(&next_nodes)
        } else {
            next_nodes.clone()
        };

        let policy = self.compiled.load().policy;
        self.all_nodes.store(Arc::new(next_nodes));
        self.compiled
            .store(Arc::new(CompiledBackendSet::compile(healthy_nodes, policy)));
    }

    /// 原位热更新负载均衡策略。
    pub fn reconfigure_policy(&self, policy: LbPolicy) -> bool {
        let _write_guard = self.write_lock.lock();
        let current = self.compiled.load();
        if current.policy == policy {
            return false;
        }
        let nodes = current.nodes.to_vec();
        self.compiled
            .store(Arc::new(CompiledBackendSet::compile(nodes, policy)));
        true
    }

    /// 原位热更新健康检查配置。
    pub fn reconfigure_health_check(&self, config: Option<&HealthCheckConfig>) {
        let _write_guard = self.write_lock.lock();
        let all_nodes = self.all_nodes.load_full();
        let policy = self.compiled.load().policy;

        match config {
            Some(cfg) => {
                let fallback_sni = all_nodes
                    .first()
                    .and_then(|n| n.instance.sni_host.as_deref());
                let hc_runtime = HealthCheckRuntimeConfig::from_config(
                    Some(cfg),
                    &self.service_name,
                    fallback_sni,
                );
                let old_health = self.health_map.load();
                let mut new_health = HashMap::with_capacity(all_nodes.len());
                for node in all_nodes.iter() {
                    let id = &node.instance.instance_id;
                    let st = old_health.get(id).cloned().unwrap_or_default();
                    new_health.insert(id.clone(), st);
                }
                let inst_refs: Vec<Arc<ServiceInstance>> =
                    all_nodes.iter().map(|n| n.instance.clone()).collect();
                let new_backends = build_health_backends(&inst_refs, hc_runtime.default_port, None);

                self.health_map.store(Arc::new(new_health));
                self.health_backends.store(Arc::new(new_backends));
                *self.last_health_check_at.lock() = None;
                self.hc_config.store(Arc::new(hc_runtime));

                let healthy_nodes = self.filter_healthy_nodes(&all_nodes);
                self.compiled
                    .store(Arc::new(CompiledBackendSet::compile(healthy_nodes, policy)));

                log::info!(
                    "服务 [{}] 的健康检查配置已热更新（类型={}，间隔={}s）",
                    self.service_name,
                    cfg.check_type,
                    cfg.interval_secs
                );
            }
            None => {
                self.hc_config
                    .store(Arc::new(HealthCheckRuntimeConfig::default()));
                self.health_backends.store(Arc::new(HashMap::new()));
                self.compiled.store(Arc::new(CompiledBackendSet::compile(
                    (*all_nodes).clone(),
                    policy,
                )));
                log::info!("服务 [{}] 的健康检查已禁用", self.service_name);
            }
        }
    }

    /// 无锁前置门控：检查健康检查是否启用、间隔是否到期并抢占执行槽位。
    ///
    /// 由调度器在 `tokio::spawn` 之前调用，未启用或未到期的服务零任务派发、零信号量竞争。
    pub(crate) fn try_acquire_health_check_slot(&self, now: Instant) -> bool {
        let hc_cfg = self.hc_config.load();
        if !hc_cfg.enabled || hc_cfg.checker.is_none() {
            return false;
        }
        {
            let last_guard = self.last_health_check_at.lock();
            if let Some(last) = *last_guard
                && now.duration_since(last) < hc_cfg.interval
            {
                return false;
            }
        }
        if self
            .check_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        // 二次检查间隔防止并发抢占与更新间隔竞态
        let mut last_guard = self.last_health_check_at.lock();
        if let Some(last) = *last_guard
            && now.duration_since(last) < hc_cfg.interval
        {
            self.check_in_progress.store(false, Ordering::Release);
            return false;
        }
        *last_guard = Some(now);
        true
    }

    /// 当已抢占槽位但在信号量等待前取消或退出时归还槽位。
    pub(crate) fn release_health_check_slot(&self) {
        self.check_in_progress.store(false, Ordering::Release);
    }

    /// 执行一轮健康检查（自动先尝试抢占执行槽位）。
    pub async fn run_health_check(&self) {
        if self.try_acquire_health_check_slot(Instant::now()) {
            self.run_health_check_acquired().await;
        }
    }

    /// 在已通过 [`Self::try_acquire_health_check_slot`] 抢占槽位的前提下执行探测。
    pub(crate) async fn run_health_check_acquired(&self) {
        struct CheckGuard<'a>(&'a AtomicBool);
        impl Drop for CheckGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = CheckGuard(&self.check_in_progress);

        let hc_cfg = self.hc_config.load_full();
        let Some(checker) = hc_cfg.checker.as_ref() else {
            return;
        };

        let nodes = self.all_nodes.load_full();
        let health_map = self.health_map.load_full();
        let backends = self.health_backends.load_full();

        let changed = if hc_cfg.parallel {
            self.probe_parallel(
                &nodes,
                checker.as_ref(),
                &health_map,
                &backends,
                hc_cfg.default_port,
                hc_cfg.probe_timeout,
            )
            .await
        } else {
            self.probe_sequential(
                &nodes,
                checker.as_ref(),
                &health_map,
                &backends,
                hc_cfg.default_port,
                hc_cfg.probe_timeout,
            )
            .await
        };

        if changed {
            let _write_guard = self.write_lock.lock();
            if self.hc_config.load().enabled {
                let latest = self.all_nodes.load();
                let policy = self.compiled.load().policy;
                let healthy_nodes = self.filter_healthy_nodes(&latest);
                self.compiled
                    .store(Arc::new(CompiledBackendSet::compile(healthy_nodes, policy)));
            }
        }
    }

    async fn probe_sequential(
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
            if check_one_node(node, checker, state, backend, default_port, probe_timeout).await {
                changed = true;
            }
        }
        changed
    }

    async fn probe_parallel(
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
                    )
                    .await
                }
            })
            .collect();
        let results: Vec<bool> = iter(futures).buffer_unordered(64).collect().await;
        results.into_iter().any(|c| c)
    }

    fn filter_healthy_nodes(&self, nodes: &[Arc<LbNode>]) -> Vec<Arc<LbNode>> {
        let map = self.health_map.load();
        nodes
            .iter()
            .filter(|n| {
                map.get(&n.instance.instance_id)
                    .map(|h| h.ready())
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }
}

async fn check_one_node(
    node: &Arc<LbNode>,
    checker: &(dyn HealthCheck + Send + Sync),
    state: Option<&HealthState>,
    prebuild_backend: Option<&Backend>,
    default_port: u16,
    probe_timeout: Duration,
) -> bool {
    let port = node.instance.effective_port(default_port == 443);
    let backend = match prebuild_backend {
        Some(b) => b,
        None => {
            if let Some(h) = state
                && h.observe_health(false, checker.health_threshold(false))
            {
                crate::metrics::HC_FAILURES.inc();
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
                crate::metrics::HC_FAILURES.inc();
                log::warn!("健康检查: 实例 [{}] 变更状态为不健康: {}", summary, e);
            } else if was_known_unhealthy {
                crate::metrics::HC_RECOVERIES.inc();
                log::info!("健康检查: 实例 [{}] 恢复健康", summary);
            } else {
                log::info!("健康检查: 实例 [{}] 首次探明健康", summary);
            }
            return true;
        }
    }
    false
}
