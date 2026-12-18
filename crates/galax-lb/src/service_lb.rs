use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use galax_model::{HealthCheckConfig, LbPolicy, ServiceInstance};
use parking_lot::Mutex;

use crate::compiled::CompiledBackendSet;
use crate::metrics::LoadBalancerMetrics;
use crate::node::LbNode;

mod active_health;
mod outlier;

use active_health::{ActiveHealthTracker, HealthCheckSlotGuard};
use outlier::PassiveOutlierTracker;

/// 非当前基准策略视图的空闲驱逐 TTL（秒）。
///
/// 旧运行代际在配置切换后通常在数秒至数分钟内排空，超过该空闲窗口未再被访问的
/// 历史策略视图将在下次快照刷新时自动驱逐，避免长跑后持续重编已淘汰策略视图。
const POLICY_VIEW_TTL_SECS: u64 = 300;

/// 缓存的非基准策略视图条目，记录最近访问时间以支持 TTL 自动驱逐。
struct PolicyViewEntry {
    view: Arc<CompiledBackendSet>,
    /// 相对 `ServiceLoadBalancer::created_at` 的最近访问单调秒数
    last_access_secs: AtomicU64,
    /// 该视图编译时对应的健康快照代际；与当前代际不一致时在下次访问时按需惰性重编。
    generation: u64,
}

/// 单个服务的负载均衡器容器。
///
/// 职责收口于无锁主选点快照（`compiled: ArcSwap<CompiledBackendSet>`）与多代际策略视图协调；
/// 主动探活状态机由 [`ActiveHealthTracker`] 承载，被动 Outlier 摘除由 [`PassiveOutlierTracker`] 承载。
pub struct ServiceLoadBalancer {
    service_name: String,
    created_at: Instant,
    all_nodes: ArcSwap<Vec<Arc<LbNode>>>,
    /// 热路径唯一读取的编译期后端快照（健康节点切片 + 预编译选择器 + track_conns）。
    compiled: ArcSwap<CompiledBackendSet>,
    /// 非当前基准策略的选择器视图，供旧运行代际在策略切换后继续使用其固定策略（带 TTL 自动驱逐）。
    policy_views: DashMap<LbPolicy, PolicyViewEntry>,
    /// 健康节点快照代际，每次发布新编译快照递增，驱动策略视图按需惰性刷新。
    policy_view_generation: AtomicU64,
    active_health: ActiveHealthTracker,
    passive_outlier: PassiveOutlierTracker,
    write_lock: Mutex<()>,
    /// 被动健康检查状态变更待合并刷新标记，避免多 Worker 在 `write_lock` 上排队重编快照
    passive_refresh_dirty: AtomicBool,
    metrics: Arc<LoadBalancerMetrics>,
    /// 服务发现订阅是否已终止；终止后旧绑定不可继续复用，需由注册表懒加载重建
    watch_closed: AtomicBool,
}

impl ServiceLoadBalancer {
    /// 测试辅助：构造单个服务的负载均衡器并使用独立指标注册表。
    #[cfg(test)]
    pub(crate) fn new(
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
        let active_health = ActiveHealthTracker::new(&service_name, &nodes, health_check_cfg);
        let compiled = CompiledBackendSet::compile(nodes.clone(), policy);
        Self {
            service_name,
            created_at: Instant::now(),
            all_nodes: ArcSwap::new(Arc::new(nodes)),
            compiled: ArcSwap::new(Arc::new(compiled)),
            policy_views: DashMap::new(),
            policy_view_generation: AtomicU64::new(0),
            active_health,
            passive_outlier: PassiveOutlierTracker::new(),
            write_lock: Mutex::new(()),
            passive_refresh_dirty: AtomicBool::new(false),
            metrics,
            watch_closed: AtomicBool::new(false),
        }
    }

    /// 标记实例订阅已终止，供持有旧绑定的调用方感知并转向注册表重新懒加载。
    pub(crate) fn mark_watch_closed(&self) {
        self.watch_closed.store(true, Ordering::Release);
    }

    /// 实例订阅是否已终止。
    #[inline]
    pub fn is_watch_closed(&self) -> bool {
        self.watch_closed.load(Ordering::Acquire)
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
        drop(current);
        let compiled = self.compiled_for_policy_slow(policy);
        let node = compiled.choose(key)?;
        Some((node, compiled.track_conns))
    }

    /// 测试辅助：获取当前已编译的健康后端集合。
    #[cfg(test)]
    #[inline]
    pub(crate) fn healthy_nodes(&self) -> Arc<CompiledBackendSet> {
        self.compiled.load_full()
    }

    /// 获取指定运行代际策略对应的健康后端快照。
    #[inline]
    pub fn healthy_nodes_for_policy(&self, policy: LbPolicy) -> Arc<CompiledBackendSet> {
        let current = self.compiled.load_full();
        if current.policy == policy {
            return current;
        }
        self.compiled_for_policy_slow(policy)
    }

    #[inline]
    fn elapsed_secs(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    /// 策略切换过渡期慢路径：按需编译并缓存非当前基准策略的选择器视图。
    ///
    /// # 设计原理（Why）
    /// 无锁读取缓存命中路径性能最好；未命中时必须在 `write_lock` 下重新读取最新基准快照
    /// 后再编译并写入缓存，避免与 `publish_healthy_snapshot` 的视图刷新交错，导致基于旧节点
    /// 集合编译的视图覆盖刷新后的新视图。
    fn compiled_for_policy_slow(&self, policy: LbPolicy) -> Arc<CompiledBackendSet> {
        let now_secs = self.elapsed_secs();
        let generation = self.policy_view_generation.load(Ordering::Acquire);
        if let Some(entry) = self.policy_views.get(&policy)
            && entry.generation == generation
        {
            entry.last_access_secs.store(now_secs, Ordering::Relaxed);
            return entry.view.clone();
        }
        let _write_guard = self.write_lock.lock();
        let latest = self.compiled.load_full();
        if latest.policy == policy {
            return latest;
        }
        let generation = self.policy_view_generation.load(Ordering::Acquire);
        if let Some(entry) = self.policy_views.get(&policy)
            && entry.generation == generation
        {
            entry.last_access_secs.store(now_secs, Ordering::Relaxed);
            return entry.view.clone();
        }
        let view = Arc::new(CompiledBackendSet::compile(latest.nodes.to_vec(), policy));
        self.policy_views.insert(
            policy,
            PolicyViewEntry {
                view: view.clone(),
                last_access_secs: AtomicU64::new(now_secs),
                generation,
            },
        );
        view
    }

    /// 节点或健康状态变化后仅驱逐超过 TTL 未访问的历史视图；活跃视图在下次被访问时
    /// 依据代际号按需惰性重编，避免每次快照刷新为所有旧策略全量重建 WRR/哈希环。
    fn prune_expired_policy_views(&self) {
        let now_secs = self.elapsed_secs();
        let mut expired = Vec::new();
        for entry in self.policy_views.iter() {
            let last_access = entry.value().last_access_secs.load(Ordering::Relaxed);
            if now_secs.saturating_sub(last_access) >= POLICY_VIEW_TTL_SECS {
                expired.push(*entry.key());
            }
        }
        for policy in expired {
            self.policy_views.remove(&policy);
        }
    }

    /// 在持有 `write_lock` 的前提下基于节点集合重编健康快照并刷新策略视图。
    fn publish_healthy_snapshot(&self, nodes: &[Arc<LbNode>]) {
        self.passive_refresh_dirty.store(false, Ordering::Release);
        let active_healthy = self.active_health.filter_healthy(nodes);
        let healthy_nodes = self
            .passive_outlier
            .filter_active_healthy(&self.service_name, active_healthy);
        let policy = self.compiled.load().policy;
        self.compiled
            .store(Arc::new(CompiledBackendSet::compile(healthy_nodes, policy)));
        self.policy_view_generation.fetch_add(1, Ordering::AcqRel);
        self.prune_expired_policy_views();
    }

    /// 非阻塞合并刷新被动健康检查变更，避免多 Worker 在 `write_lock` 上排队重编快照。
    ///
    /// # 设计原理（Why）
    /// 采用 `dirty 标记 + try_lock + 释放后复检` 协议：若其他线程已持有 `write_lock`，
    /// 当前 Worker 直接返回不阻塞数据面；持锁方在释放锁前与释放锁后会复检 `dirty` 标记
    /// 并合并执行一次最新快照重编，既保证最终一致性又消除锁竞争尾延迟抖动。
    fn try_flush_passive_refresh(&self) {
        loop {
            let Some(guard) = self.write_lock.try_lock() else {
                return;
            };
            if !self.passive_refresh_dirty.swap(false, Ordering::AcqRel) {
                return;
            }
            let latest = self.all_nodes.load();
            self.publish_healthy_snapshot(&latest);
            drop(guard);
            if !self.passive_refresh_dirty.load(Ordering::Acquire) {
                return;
            }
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

    /// 在阻塞线程池应用全量实例快照更新，避免大集群选择器/健康映射重编占用 Tokio 工作线程。
    ///
    /// # 设计原理（Why）
    /// 发现推送（如 Nacos 高频变更）触发的 `update_instances_snapshot` 会同步构建节点表、
    /// 主动健康映射、被动状态清理并重编选择器与历史策略视图；大集群下 CPU 开销可观，
    /// 直接在异步 watch 任务中执行会阻塞 Tokio worker，故统一卸载到阻塞线程池。
    pub(crate) async fn update_instances_snapshot_off_thread(
        self: &Arc<Self>,
        new_instances: Arc<[Arc<ServiceInstance>]>,
    ) {
        let lb = Arc::clone(self);
        let service_name = self.service_name.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            lb.update_instances_snapshot(new_instances.as_ref());
        })
        .await
        {
            if error.is_panic() {
                log::error!(
                    "服务 [{}] 实例快照后台更新任务发生 panic: {:?}",
                    service_name,
                    error
                );
            } else {
                log::warn!(
                    "服务 [{}] 实例快照后台更新任务异常退出: {:?}",
                    service_name,
                    error
                );
            }
        }
    }

    /// 是否存在等待后台消费的被动健康快照脏标记。
    #[inline]
    pub(crate) fn has_pending_passive_refresh(&self) -> bool {
        self.passive_refresh_dirty.load(Ordering::Acquire)
    }

    /// 记录一次上游请求的被动健康检查结果（Outlier Detection）。
    ///
    /// 热路径仅更新分片原子状态并在触发摘除/恢复时置位脏标记，不在此处同步重编
    /// 健康后端快照；重编由控制面被动健康刷新循环经
    /// [`crate::LoadBalancerRegistry::flush_all_passive_refreshes`] 周期扫描并调用
    /// [`Self::flush_passive_refresh_off_thread`] 卸载到阻塞线程池执行，避免阻塞 Pingora 工作线程。
    pub fn record_passive_outcome(&self, instance_id: &str, success: bool) {
        if self
            .passive_outlier
            .record_outcome(&self.service_name, instance_id, success)
        {
            self.passive_refresh_dirty.store(true, Ordering::Release);
        }
    }

    /// 在阻塞线程池消费被动健康脏快照（由控制面被动健康刷新循环周期调用）。
    ///
    /// # 设计原理（Why）
    /// 摘除/恢复触发的 `CompiledBackendSet::compile` 在大集群与一致性哈希策略下开销可观，
    /// 放到独立阻塞任务可避免占用 Pingora 请求工作线程；脏标记合并保证同一窗口内多次
    /// 状态变化只执行一次快照重编。
    pub(crate) async fn flush_passive_refresh_off_thread(self: &Arc<Self>) {
        if !self.has_pending_passive_refresh() {
            return;
        }
        let lb = Arc::clone(self);
        let service_name = self.service_name.clone();
        match tokio::task::spawn_blocking(move || lb.try_flush_passive_refresh()).await {
            Ok(()) => {}
            Err(error) if error.is_panic() => {
                log::error!(
                    "被动健康快照后台重编任务 panic [service={}]: {:?}",
                    service_name,
                    error
                );
            }
            Err(error) => {
                log::warn!(
                    "被动健康快照后台重编任务异常退出 [service={}]: {:?}",
                    service_name,
                    error
                );
            }
        }
    }

    /// 零拷贝增量更新服务实例快照：未变更节点直接复用 `Arc<LbNode>`，保留连接计数与预解析 IP。
    pub fn update_instances_snapshot(&self, new_instances: &[Arc<ServiceInstance>]) {
        let _write_guard = self.write_lock.lock();
        let old_nodes = self.all_nodes.load();
        let old_by_id: HashMap<&str, &Arc<LbNode>> = old_nodes
            .iter()
            .map(|n| (n.instance.instance_id.as_str(), n))
            .collect();

        if old_nodes.len() == new_instances.len() {
            // 无变化判断必须同时要求新旧实例 ID 均唯一，否则重复 ID 可能把
            // 实际已变化的列表误判为未变更而跳过刷新
            let mut seen_ids = HashSet::with_capacity(new_instances.len());
            let unchanged = old_by_id.len() == old_nodes.len()
                && new_instances.iter().all(|new_i| {
                    seen_ids.insert(new_i.instance_id.as_str())
                        && old_by_id
                            .get(new_i.instance_id.as_str())
                            .is_some_and(|old_node| old_node.instance.as_ref() == new_i.as_ref())
                });
            if unchanged {
                return;
            }
        }

        let mut next_nodes = Vec::with_capacity(new_instances.len());
        let mut endpoint_changed_ids = HashSet::new();
        for new_inst in new_instances {
            if let Some(old_node) = old_by_id.get(new_inst.instance_id.as_str()) {
                if old_node.instance.as_ref() == new_inst.as_ref() {
                    next_nodes.push((*old_node).clone());
                } else {
                    let old_inst = old_node.instance.as_ref();
                    if old_inst.ip != new_inst.ip
                        || old_inst.port != new_inst.port
                        || old_inst.sni_host != new_inst.sni_host
                    {
                        endpoint_changed_ids.insert(new_inst.instance_id.clone());
                    }
                    next_nodes.push(Arc::new(LbNode::with_shared_conns(
                        new_inst.clone(),
                        old_node.shared_conns(),
                    )));
                }
            } else {
                next_nodes.push(Arc::new(LbNode::new(new_inst.clone())));
            }
        }

        self.active_health
            .sync_on_instances_changed(&self.service_name, &next_nodes);
        self.all_nodes.store(Arc::new(next_nodes.clone()));
        self.passive_outlier.retain_nodes(&next_nodes);
        self.passive_outlier.reset_instances(&endpoint_changed_ids);
        self.publish_healthy_snapshot(&next_nodes);
        drop(_write_guard);
        if self.passive_refresh_dirty.load(Ordering::Acquire) {
            self.try_flush_passive_refresh();
        }
    }

    /// 原位热更新负载均衡策略。
    ///
    /// # 设计原理（Why）
    /// 策略切换后仍有在途代际请求按旧策略选点。直接把旧基准编译快照按旧策略放入
    /// `policy_views` 缓存，使这些请求零编译命中过渡视图，避免在 Pingora worker
    /// 热路径上同步加锁重新编译；新基准策略由 `compiled` 直接服务，不保留重复副本。
    pub fn reconfigure_policy(&self, policy: LbPolicy) -> bool {
        let _write_guard = self.write_lock.lock();
        let current = self.compiled.load_full();
        if current.policy == policy {
            return false;
        }
        let old_policy = current.policy;
        let now_secs = self.elapsed_secs();
        self.policy_views.insert(
            old_policy,
            PolicyViewEntry {
                view: current.clone(),
                last_access_secs: AtomicU64::new(now_secs),
                generation: self.policy_view_generation.load(Ordering::Acquire),
            },
        );
        let nodes = current.nodes.to_vec();
        drop(current);
        self.compiled
            .store(Arc::new(CompiledBackendSet::compile(nodes, policy)));
        // 新基准策略由 compiled 直接服务，无需在策略视图中保留重复副本
        self.policy_views.remove(&policy);
        true
    }

    /// 原位热更新健康检查配置。
    pub fn reconfigure_health_check(&self, config: Option<&HealthCheckConfig>) {
        let _write_guard = self.write_lock.lock();
        if self.active_health.is_config_unchanged(config) {
            return;
        }
        let all_nodes = self.all_nodes.load_full();
        self.active_health
            .reconfigure(&self.service_name, &all_nodes, config);
        self.publish_healthy_snapshot(&all_nodes);
        drop(_write_guard);
        if self.passive_refresh_dirty.load(Ordering::Acquire) {
            self.try_flush_passive_refresh();
        }
    }

    /// 无锁前置门控：检查健康检查是否启用、间隔是否到期并抢占执行槽位。
    ///
    /// 返回的守卫须持有至 [`Self::run_health_check_acquired`] 完成，取消时随 future 析构释放。
    pub(crate) fn try_acquire_health_check_slot(
        &self,
        now: Instant,
    ) -> Option<HealthCheckSlotGuard<'_>> {
        self.active_health.try_acquire_slot(now)
    }

    /// 执行一轮健康检查（自动先尝试抢占执行槽位）。
    pub async fn run_health_check(&self) {
        if let Some(_slot) = self.try_acquire_health_check_slot(Instant::now()) {
            self.run_health_check_acquired().await;
        }
    }

    /// 在已持有槽位守卫的前提下执行探测。
    pub(crate) async fn run_health_check_acquired(&self) {
        let nodes = self.all_nodes.load_full();
        if self
            .active_health
            .run_probe_acquired(&nodes, &self.metrics)
            .await
        {
            let write_guard = self.write_lock.lock();
            if self.active_health.is_enabled() {
                let latest = self.all_nodes.load();
                self.publish_healthy_snapshot(&latest);
            }
            drop(write_guard);
            if self.passive_refresh_dirty.load(Ordering::Acquire) {
                self.try_flush_passive_refresh();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::outlier::PASSIVE_FAILURE_THRESHOLD;
    use super::*;
    use galax_model::LbPolicy;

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
        lb.try_flush_passive_refresh();
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");

        // 模拟 b 也被摘除时触发 Fail-Open 放行全部活跃节点，避免雪崩
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            lb.record_passive_outcome("b", false);
        }
        lb.try_flush_passive_refresh();
        assert_eq!(lb.healthy_instances().len(), 2);

        // b 恢复健康后仅剩 a 处于被动摘除期
        lb.record_passive_outcome("b", true);
        lb.try_flush_passive_refresh();
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");

        // 模拟 a 的摘除冷却期已满，由正在承载流量的 b 的请求触发过期清理与重编译恢复
        lb.passive_outlier.expire_ejection_for_test("a");
        lb.record_passive_outcome("b", true);
        lb.try_flush_passive_refresh();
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
        let initial_hc = lb.active_health.runtime_config();
        assert!(initial_hc.enabled);
        assert!(!initial_hc.used_sni);
        assert_eq!(initial_hc.probe_host, "dns-svc");

        let mut inst = mk_inst("dns-1", 8080);
        inst.sni_host = Some("api.internal.example".to_string());
        lb.update_instances_snapshot(&[Arc::new(inst)]);

        let refreshed_hc = lb.active_health.runtime_config();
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
        assert!(
            lb.policy_views.contains_key(&LbPolicy::RoundRobin),
            "切换基准策略后应保留旧策略的已编译视图供在途代际请求命中"
        );

        let (picked, _) = lb
            .select_primary_with_policy(LbPolicy::LeastConnections, None)
            .expect("旧代际策略视图应继续可用");
        assert_eq!(
            picked.instance.instance_id, "b",
            "旧代际必须继续按 LeastConnections 选择，而不能读取新基准策略"
        );
        drop(first);
    }

    #[test]
    fn test_policy_view_refreshes_after_instance_snapshot_update() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081)],
            LbPolicy::RoundRobin,
            None,
        );
        let _old_view = lb.healthy_nodes_for_policy(LbPolicy::LeastConnections);
        lb.update_instances_snapshot(&[Arc::new(mk_inst("b", 8082))]);

        let view = lb.healthy_nodes_for_policy(LbPolicy::LeastConnections);
        assert_eq!(view.nodes.len(), 1);
        assert_eq!(view.nodes[0].instance.instance_id, "b");
        let (picked, _) = lb
            .select_primary_with_policy(LbPolicy::LeastConnections, None)
            .expect("缓存视图应随实例快照刷新");
        assert_eq!(picked.instance.instance_id, "b");
    }

    #[test]
    fn test_tcp_health_check_does_not_rebuild_for_sni() {
        let hc_cfg = galax_model::HealthCheckConfig {
            check_type: galax_model::HealthCheckType::Tcp,
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health".to_string(),
            parallel: false,
        };
        let lb = ServiceLoadBalancer::new(
            "tcp-svc".to_string(),
            Vec::new(),
            LbPolicy::RoundRobin,
            Some(&hc_cfg),
        );
        let initial_hc = lb.active_health.runtime_config();
        assert!(!initial_hc.used_sni);
        assert_eq!(initial_hc.probe_host, "tcp-svc");

        let mut inst = mk_inst("tcp-1", 8080);
        inst.sni_host = Some("api.internal.example".to_string());
        lb.update_instances_snapshot(&[Arc::new(inst)]);

        let after_hc = lb.active_health.runtime_config();
        assert!(!after_hc.used_sni, "TCP 探针不使用 Host 头");
        assert_eq!(after_hc.probe_host, "tcp-svc");
    }

    #[test]
    fn test_update_instances_snapshot_duplicate_id_not_treated_unchanged() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        let duplicate = Arc::new(mk_inst("a", 8081));
        lb.update_instances_snapshot(&[duplicate.clone(), duplicate]);

        let ids: Vec<String> = lb
            .all_instances()
            .iter()
            .map(|inst| inst.instance_id.clone())
            .collect();
        assert_eq!(
            ids,
            vec!["a", "a"],
            "重复 ID 快照不得被误判为无变化而保留已移除节点"
        );
    }

    #[test]
    fn test_endpoint_change_resets_passive_outlier_state() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            lb.record_passive_outcome("a", false);
        }
        lb.try_flush_passive_refresh();
        assert_eq!(lb.healthy_instances().len(), 1, "实例 a 应被临时摘除");

        let mut changed_a = mk_inst("a", 8081);
        changed_a.ip = "127.0.0.2".to_string();
        lb.update_instances_snapshot(&[Arc::new(changed_a), Arc::new(mk_inst("b", 8082))]);
        assert_eq!(
            lb.healthy_instances().len(),
            2,
            "实例端点变化后旧端点的被动摘除状态应被清除"
        );
    }

    #[test]
    fn test_policy_views_ttl_eviction() {
        let mut lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        // 回拨 created_at 制造充足的单调时钟窗口，便于测试 TTL 过期驱逐
        lb.created_at = Instant::now()
            .checked_sub(std::time::Duration::from_secs(POLICY_VIEW_TTL_SECS + 60))
            .expect("测试单调时钟回拨应成功");

        let _ = lb.healthy_nodes_for_policy(LbPolicy::Random);
        let _ = lb.healthy_nodes_for_policy(LbPolicy::ConsistentHash);
        assert_eq!(lb.policy_views.len(), 2);

        // 将 Random 视图标记为早已过期，ConsistentHash 保持活跃
        if let Some(entry) = lb.policy_views.get(&LbPolicy::Random) {
            entry.last_access_secs.store(0, Ordering::Relaxed);
        }

        // 触发快照刷新，过期的 Random 视图应被驱逐，活跃的 ConsistentHash 应保留
        lb.update_instances_snapshot(&[Arc::new(mk_inst("a", 8081))]);
        assert!(
            !lb.policy_views.contains_key(&LbPolicy::Random),
            "超过 TTL 的历史策略视图应在刷新时被驱逐"
        );
        assert!(
            lb.policy_views.contains_key(&LbPolicy::ConsistentHash),
            "活跃的旧代际策略视图应保留"
        );
    }

    #[test]
    fn test_passive_refresh_coalescing_does_not_block_or_lose_update() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        // 模拟控制面或其他 Worker 正持有 write_lock
        let guard = lb.write_lock.lock();
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            // 同线程持锁时调用 record_passive_outcome：若为阻塞 lock() 会立即死锁；
            // 非阻塞合并刷新应直接置位 dirty 并立即返回
            lb.record_passive_outcome("a", false);
        }
        assert!(
            lb.passive_refresh_dirty.load(Ordering::Acquire),
            "持锁期间触发的被动摘除应置位 dirty 标记"
        );
        drop(guard);

        // 释放锁后由接力刷新一次性合并生效
        lb.try_flush_passive_refresh();
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");
    }

    #[test]
    fn test_record_passive_outcome_only_marks_dirty_until_background_flush() {
        let lb = ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081), mk_inst("b", 8082)],
            LbPolicy::RoundRobin,
            None,
        );
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            lb.record_passive_outcome("a", false);
        }
        assert_eq!(
            lb.healthy_instances().len(),
            2,
            "请求热路径记录失败只置脏标记，不同步阻塞等待快照重编"
        );
        assert!(lb.passive_refresh_dirty.load(Ordering::Acquire));
        lb.try_flush_passive_refresh();
        let healthy = lb.healthy_instances();
        assert_eq!(healthy.len(), 1);
        assert_eq!(healthy[0].instance_id, "b");
    }

    #[tokio::test]
    async fn test_update_instances_snapshot_off_thread_applies_snapshot() {
        let lb = Arc::new(ServiceLoadBalancer::new(
            "svc".to_string(),
            vec![mk_inst("a", 8081)],
            LbPolicy::RoundRobin,
            None,
        ));
        let snapshot: Arc<[Arc<ServiceInstance>]> =
            vec![Arc::new(mk_inst("a", 8081)), Arc::new(mk_inst("b", 8082))].into();
        lb.update_instances_snapshot_off_thread(snapshot).await;
        let ids: Vec<String> = lb
            .healthy_instances()
            .into_iter()
            .map(|inst| inst.instance_id.clone())
            .collect();
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    }
}
