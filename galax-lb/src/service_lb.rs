use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use galax_model::{HealthCheckConfig, LbPolicy, ServiceInstance};
use parking_lot::Mutex;
use pingora_load_balancing::Backend;

use crate::compiled::CompiledBackendSet;
use crate::health_check::{HealthCheckRuntimeConfig, HealthState, build_health_backends};
use crate::metrics::LoadBalancerMetrics;
use crate::node::LbNode;

mod health;

use health::PassiveOutlierState;

/// 单个服务的负载均衡器容器。
///
/// 热路径通过 `compiled: ArcSwap<CompiledBackendSet>` 单次无锁加载完成选点与连接追踪判定，
/// 冷路径在 `write_lock` 串行保护下以不可变快照整体替换，消除并发读写撕裂与热路径锁竞争。
pub struct ServiceLoadBalancer {
    service_name: String,
    all_nodes: ArcSwap<Vec<Arc<LbNode>>>,
    /// 热路径唯一读取的编译期后端快照（健康节点切片 + 预编译选择器 + track_conns）。
    compiled: ArcSwap<CompiledBackendSet>,
    /// 非当前基准策略的选择器视图，供旧运行代际在策略切换后继续使用其固定策略。
    policy_views: DashMap<LbPolicy, Arc<CompiledBackendSet>>,
    /// 单一健康检查运行时配置快照，消除多原子字段并发更新的配置撕裂。
    hc_config: ArcSwap<HealthCheckRuntimeConfig>,
    health_map: ArcSwap<HashMap<String, Arc<HealthState>>>,
    health_backends: ArcSwap<HashMap<String, Backend>>,
    last_health_check_at: Mutex<Option<Instant>>,
    check_in_progress: AtomicBool,
    /// 被动健康检查（Outlier Detection）状态表与无锁快路径门控
    passive_states: Mutex<HashMap<String, PassiveOutlierState>>,
    has_passive_outliers: AtomicBool,
    /// 当前被追踪异常/摘除节点 ID 的无锁快照（通常仅 1~2 项），使健康节点的成功请求完全免锁
    passive_tracked_ids: ArcSwap<Box<[Box<str>]>>,
    /// 所有被动摘除节点中最早的到期单调时间戳（毫秒，0 表示当前无摘除节点）
    next_passive_expiry_ms: AtomicU64,
    write_lock: Mutex<()>,
    metrics: Arc<LoadBalancerMetrics>,
}

impl ServiceLoadBalancer {
    /// 构造单个服务的负载均衡器。
    pub fn new(
        service_name: String,
        initial_instances: Vec<ServiceInstance>,
        policy: LbPolicy,
        health_check_cfg: Option<&HealthCheckConfig>,
    ) -> Self {
        let arc_instances: Vec<Arc<ServiceInstance>> =
            initial_instances.into_iter().map(Arc::new).collect();
        Self::new_with_metrics(
            service_name,
            &arc_instances,
            policy,
            health_check_cfg,
            Arc::new(LoadBalancerMetrics::default()),
        )
    }

    /// 使用所属网关实例的指标创建负载均衡器（直接复用 `Arc<ServiceInstance>`，消除首建深拷贝）。
    pub(crate) fn new_with_metrics(
        service_name: String,
        initial_instances: &[Arc<ServiceInstance>],
        policy: LbPolicy,
        health_check_cfg: Option<&HealthCheckConfig>,
        metrics: Arc<LoadBalancerMetrics>,
    ) -> Self {
        let nodes: Vec<Arc<LbNode>> = initial_instances
            .iter()
            .map(|inst| Arc::new(LbNode::new(inst.clone())))
            .collect();
        let fallback_sni = nodes.iter().find_map(|n| n.instance.sni_host.as_deref());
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
            policy_views: DashMap::new(),
            hc_config: ArcSwap::new(Arc::new(hc_runtime)),
            health_map: ArcSwap::new(Arc::new(health_map)),
            health_backends: ArcSwap::new(Arc::new(backends)),
            last_health_check_at: Mutex::new(None),
            check_in_progress: AtomicBool::new(false),
            passive_states: Mutex::new(HashMap::new()),
            has_passive_outliers: AtomicBool::new(false),
            passive_tracked_ids: ArcSwap::new(Arc::new(Box::new([]))),
            next_passive_expiry_ms: AtomicU64::new(0),
            write_lock: Mutex::new(()),
            metrics,
        }
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    pub fn policy(&self) -> LbPolicy {
        self.compiled.load().policy
    }

    /// 热路径主选点：仅执行 1 次 `ArcSwap::load()` 获取完整编译快照并选点。
    #[inline]
    pub fn select_primary(&self, key: Option<&[u8]>) -> Option<(Arc<LbNode>, bool)> {
        let compiled = self.compiled.load();
        let node = compiled.choose(key)?;
        Some((node, compiled.track_conns))
    }

    /// 按运行代际固定的策略选点，不受后续基准策略热更新影响。
    ///
    /// # 设计原理（Why）
    /// 当请求代际策略与当前基准策略一致（绝大多数热路径）时，直接通过 `ArcSwap::load()`
    /// 借用守卫选点，避免 `load_full()` 带来的 `Arc` 原子引用计数写竞争。
    #[inline]
    pub fn select_primary_with_policy(
        &self,
        policy: LbPolicy,
        key: Option<&[u8]>,
    ) -> Option<(Arc<LbNode>, bool)> {
        let current = self.compiled.load();
        if current.policy == policy {
            let node = current.choose(key)?;
            return Some((node, current.track_conns));
        }
        let compiled = self.compiled_for_policy_slow(policy, &current);
        let node = compiled.choose(key)?;
        Some((node, compiled.track_conns))
    }

    /// 获取当前已编译的健康后端集合（供插件过滤/重试排除后调用 `choose_subset`）。
    #[inline]
    pub fn healthy_nodes(&self) -> Arc<CompiledBackendSet> {
        self.compiled.load_full()
    }

    /// 获取指定运行代际策略对应的健康后端快照。
    #[inline]
    pub fn healthy_nodes_for_policy(&self, policy: LbPolicy) -> Arc<CompiledBackendSet> {
        let current = self.compiled.load_full();
        if current.policy == policy {
            return current;
        }
        self.compiled_for_policy_slow(policy, &current)
    }

    /// 策略切换过渡期慢路径：按需编译并缓存非当前基准策略的选择器视图。
    fn compiled_for_policy_slow(
        &self,
        policy: LbPolicy,
        current: &CompiledBackendSet,
    ) -> Arc<CompiledBackendSet> {
        if let Some(view) = self.policy_views.get(&policy) {
            return view.clone();
        }
        let view = Arc::new(CompiledBackendSet::compile(current.nodes.to_vec(), policy));
        self.policy_views.insert(policy, view.clone());
        view
    }

    /// 节点或健康状态变化后，同步刷新所有仍被旧代际使用的策略视图。
    fn refresh_policy_views(&self, nodes: &[Arc<LbNode>]) {
        let policies: Vec<LbPolicy> = self.policy_views.iter().map(|entry| *entry.key()).collect();
        for policy in policies {
            self.policy_views.insert(
                policy,
                Arc::new(CompiledBackendSet::compile(nodes.to_vec(), policy)),
            );
        }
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

        if old_nodes.len() == new_instances.len() {
            let old_by_id_check: HashMap<&str, &ServiceInstance> = old_nodes
                .iter()
                .map(|n| (n.instance.instance_id.as_str(), n.instance.as_ref()))
                .collect();
            if new_instances.iter().all(|new_i| {
                old_by_id_check
                    .get(new_i.instance_id.as_str())
                    .is_some_and(|old_i| *old_i == new_i.as_ref())
            }) {
                return;
            }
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
                    next_nodes.push(Arc::new(LbNode::with_shared_conns(
                        new_inst.clone(),
                        old_node.shared_conns(),
                    )));
                }
            } else {
                next_nodes.push(Arc::new(LbNode::new(new_inst.clone())));
            }
        }

        let mut hc_cfg = self.hc_config.load_full();
        let healthy_nodes = if hc_cfg.enabled {
            // 初始冷启动（如 DNS 解析暂未就绪导致实例列表为空）时探针可能先以 service_name 构建了 Host 头；
            // 一旦后续快照带来带 sni_host 的实例，立即重建主动健康检查器使 HTTP/HTTPS 探针 Host/SNI 生效。
            let mut rebuilt_hc = false;
            if !hc_cfg.used_sni
                && let Some(raw_cfg) = hc_cfg.raw_config.as_ref()
                && let Some(sni) = next_nodes
                    .iter()
                    .find_map(|n| n.instance.sni_host.as_deref())
            {
                let old_host = hc_cfg.probe_host.clone();
                let rebuilt = Arc::new(HealthCheckRuntimeConfig::from_config(
                    Some(raw_cfg),
                    &self.service_name,
                    Some(sni),
                ));
                self.hc_config.store(rebuilt.clone());
                hc_cfg = rebuilt;
                rebuilt_hc = true;
                log::info!(
                    "服务 [{}] 首次获取到 SNI 主机名 [{}]，已刷新主动健康检查探针 Host 头（原={}）",
                    self.service_name,
                    sni,
                    old_host
                );
            }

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
            let prev_ref = if rebuilt_hc {
                None
            } else {
                Some(&**prev_backends)
            };
            let new_backends = build_health_backends(&inst_refs, hc_cfg.default_port, prev_ref);
            self.health_map.store(Arc::new(new_health));
            self.health_backends.store(Arc::new(new_backends));
            self.filter_healthy_nodes(&next_nodes)
        } else {
            next_nodes.clone()
        };

        let policy = self.compiled.load().policy;
        self.all_nodes.store(Arc::new(next_nodes));
        self.compiled.store(Arc::new(CompiledBackendSet::compile(
            healthy_nodes.clone(),
            policy,
        )));
        self.refresh_policy_views(&healthy_nodes);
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
            .store(Arc::new(CompiledBackendSet::compile(nodes.clone(), policy)));
        self.policy_views
            .insert(policy, Arc::new(CompiledBackendSet::compile(nodes, policy)));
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
                    .iter()
                    .find_map(|n| n.instance.sni_host.as_deref());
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
                self.compiled.store(Arc::new(CompiledBackendSet::compile(
                    healthy_nodes.clone(),
                    policy,
                )));
                self.refresh_policy_views(&healthy_nodes);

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
                let healthy_nodes = (*all_nodes).clone();
                self.compiled.store(Arc::new(CompiledBackendSet::compile(
                    healthy_nodes.clone(),
                    policy,
                )));
                self.refresh_policy_views(&healthy_nodes);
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
                self.compiled.store(Arc::new(CompiledBackendSet::compile(
                    healthy_nodes.clone(),
                    policy,
                )));
                self.refresh_policy_views(&healthy_nodes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::health::PASSIVE_FAILURE_THRESHOLD;
    use super::*;
    use galax_model::LbPolicy;
    use std::time::Duration;

    fn mk_inst(id: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        }
    }

    #[test]
    fn test_passive_outlier_ejection_fail_open_and_expiry_recovery() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        assert_eq!(lb.healthy_instances().len(), 2);

        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            lb.record_passive_outcome("a", false);
        }
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");

        // 模拟 b 也被摘除时触发 Fail-Open 放行全部活跃节点，避免雪崩
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            lb.record_passive_outcome("b", false);
        }
        assert_eq!(lb.healthy_instances().len(), 2);

        // b 恢复健康后仅剩 a 处于被动摘除期
        lb.record_passive_outcome("b", true);
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");

        // 模拟 a 的摘除冷却期已满，由正在承载流量的 b 的请求触发过期清理与重编译恢复
        {
            let mut states = lb.passive_states.lock();
            if let Some(st) = states.get_mut("a") {
                st.ejected_until = Some(Instant::now() - Duration::from_secs(1));
            }
            lb.sync_passive_fast_gate(&states);
        }
        lb.record_passive_outcome("b", true);
        let recovered = lb.healthy_instances();
        assert_eq!(
            recovered.len(),
            2,
            "过期摘除节点应由其他节点请求触发自动恢复"
        );
    }

    #[test]
    fn test_active_hc_refreshes_host_when_sni_arrives_after_empty_startup() {
        let hc_cfg = galax_model::HealthCheckConfig {
            check_type: galax_model::HealthCheckType::Http,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health".to_string(),
            parallel: false,
        };
        let lb = ServiceLoadBalancer::new(
            "dns-svc".to_string(),
            Vec::new(),
            LbPolicy::RoundRobin,
            Some(&hc_cfg),
        );
        let initial_hc = lb.hc_config.load();
        assert!(initial_hc.enabled);
        assert!(!initial_hc.used_sni);
        assert_eq!(initial_hc.probe_host, "dns-svc");

        let mut inst = mk_inst("dns-1", 8080);
        inst.sni_host = Some("api.internal.example".to_string());
        lb.update_instances_snapshot(&[Arc::new(inst)]);

        let refreshed_hc = lb.hc_config.load();
        assert!(refreshed_hc.used_sni);
        assert_eq!(refreshed_hc.probe_host, "api.internal.example");
    }

    #[test]
    fn test_policy_view_keeps_old_generation_semantics_after_base_policy_change() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        let old_view = lb.healthy_nodes_for_policy(LbPolicy::LeastConnections);
        assert_eq!(old_view.policy, LbPolicy::LeastConnections);

        let first = old_view.nodes[0].acquire_in_flight();
        assert!(lb.reconfigure_policy(LbPolicy::Random));

        let (picked, _) = lb
            .select_primary_with_policy(LbPolicy::LeastConnections, None)
            .expect("旧代际策略视图应继续可用");
        assert_eq!(
            picked.instance.instance_id, "b",
            "旧代际必须继续按 LeastConnections 选择，而不能读取新基准策略"
        );
        drop(first);
    }
}
