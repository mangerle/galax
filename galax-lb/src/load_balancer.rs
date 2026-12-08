use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use galax_discovery::ServiceInstance;
use parking_lot::Mutex;

use crate::health_check::HealthState;
use pingora_load_balancing::health_check::HealthCheck;

use crate::balancers::{
    ConsistentHashBalancer, LeastConnectionsBalancer, PowerOfTwoChoicesBalancer, RandomBalancer,
    RoundRobinBalancer, WeightedRandomBalancer, WeightedRoundRobinBalancer,
};

/// 负载均衡算法接口
pub trait LoadBalancer: Send + Sync {
    /// 纯策略选择：从传入的可用实例切片中挑选一个
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>>;

    /// 请求感知选择：支持传入路由键（如客户端 IP / 哈希键）用于一致性哈希等策略。
    /// 默认忽略 `key` 并委托给 [`Self::choose`]。
    fn choose_with_key(
        &self,
        instances: &[Arc<ServiceInstance>],
        _key: Option<&[u8]>,
    ) -> Option<Arc<ServiceInstance>> {
        self.choose(instances)
    }

    /// 带主快照版本号的请求感知选择。
    ///
    /// 当 `snapshot_version` 为 `Some(ver)` 时（主干全量健康实例路径），
    /// 缓存层通过比对单调 `u64` 版本号即可 O(1) 命中预编译调度表，
    /// 彻底消除每请求全切片指纹计算。
    fn choose_versioned(
        &self,
        instances: &[Arc<ServiceInstance>],
        key: Option<&[u8]>,
        _snapshot_version: Option<u64>,
    ) -> Option<Arc<ServiceInstance>> {
        self.choose_with_key(instances, key)
    }
}

/// 负载均衡策略枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LbPolicy {
    RoundRobin,
    Random,
    WeightedRoundRobin,
    WeightedRandom,
    LeastConnections,
    P2c,
    ConsistentHash,
}

impl LbPolicy {
    /// 将策略名称解析为 [`LbPolicy`]。
    ///
    /// 合法值(大小写不敏感)及别名:
    /// - `round_robin`
    /// - `random`
    /// - `weighted_round_robin`(别名 `wrr`)
    /// - `weighted_random`(别名 `wr`、`weight`)
    /// - `least_connections`(别名 `least_conn`、`lc`)
    /// - `p2c`(别名 `power_of_two_choices`)
    /// - `consistent_hash`(别名 `ch`、`ketama`)
    ///
    /// 未知名称返回 `None`,由调用方决定告警与回落策略,
    /// 避免「拼错策略名静默生效 round_robin」的排坑灾难。
    pub fn from_policy_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "round_robin" => Some(Self::RoundRobin),
            "random" => Some(Self::Random),
            "weighted_round_robin" | "wrr" => Some(Self::WeightedRoundRobin),
            "weighted_random" | "wr" | "weight" => Some(Self::WeightedRandom),
            "least_connections" | "least_conn" | "lc" => Some(Self::LeastConnections),
            "p2c" | "power_of_two_choices" => Some(Self::P2c),
            "consistent_hash" | "ch" | "ketama" => Some(Self::ConsistentHash),
            _ => None,
        }
    }
}

// ==================== 单个服务的负载均衡器容器 ====================

/// 未配置健康检查时的占位检查间隔(秒)。
/// 因 `health_enabled=false` 不会实际触发检查,仅为保持字段非零的占位值。
const DEFAULT_HEALTH_INTERVAL_SECS: u64 = 10;

/// 单个服务的负载均衡器。内部包含实例列表的原子缓存以及具体的策略算法。
struct BalancerHandle {
    policy: LbPolicy,
    balancer: Arc<dyn LoadBalancer>,
}

fn build_balancer(policy: LbPolicy) -> Arc<dyn LoadBalancer> {
    match policy {
        LbPolicy::Random => Arc::new(RandomBalancer::new()),
        LbPolicy::WeightedRoundRobin => Arc::new(WeightedRoundRobinBalancer::new()),
        LbPolicy::WeightedRandom => Arc::new(WeightedRandomBalancer::new()),
        LbPolicy::LeastConnections => Arc::new(LeastConnectionsBalancer::new()),
        LbPolicy::P2c => Arc::new(PowerOfTwoChoicesBalancer::new()),
        LbPolicy::RoundRobin => Arc::new(RoundRobinBalancer::new()),
        LbPolicy::ConsistentHash => Arc::new(ConsistentHashBalancer::new()),
    }
}

/// 主干健康实例不可变快照（绑定单调版本号，保证版本与列表原子一致）。
pub struct LbSnapshot {
    pub version: u64,
    pub instances: Arc<Vec<Arc<ServiceInstance>>>,
}

pub struct ServiceLoadBalancer {
    service_name: String,
    instances: ArcSwap<Vec<Arc<ServiceInstance>>>,
    /// 策略与算法实例原子槽：支持原位热切换，无需驱逐 LB 或丢失健康状态与连接计数
    balancer: ArcSwap<BalancerHandle>,

    /// 是否启用了健康检查(未配置的服务不走此路径)
    health_enabled: AtomicBool,
    /// instance_id → Arc<HealthState> 的原子映射。
    /// 值用 Arc 共享:HealthState::clone 会复制出独立 ArcSwap,并行检查若取克隆副本,
    /// observe_health 的 store 只写副本、从不写回 map,状态翻转将全部丢失。
    health_map: ArcSwap<HashMap<String, Arc<HealthState>>>,
    /// Pingora HealthCheck trait 实现(TcpHealthCheck/HttpHealthCheck)
    health_checker: Mutex<Option<Arc<dyn HealthCheck + Send + Sync>>>,
    /// 健康检查间隔(秒)，从配置中读取
    health_interval_secs: AtomicU64,
    /// 是否并发探测
    health_parallel: AtomicBool,
    /// 上次健康检查的单调时间（使用 Instant 预防 NTP 调时影响）
    last_health_check_at: Mutex<Option<std::time::Instant>>,
    /// 一轮检查是否仍在进行(耗时超过间隔时防止下一轮并发重叠)
    check_in_progress: AtomicBool,
    /// 健康实例列表与单调版本号的原子快照
    healthy_snapshot: ArcSwap<LbSnapshot>,
    /// 单调递增的快照版本生成器
    snapshot_seq: AtomicU64,
    /// 预构建的 Pingora Backend 映射（instance_id -> Backend），消除每轮探测的字符串拼接与构造
    health_backends: ArcSwap<HashMap<String, pingora_load_balancing::Backend>>,
    /// 兜底端口(https → 443,其余 → 80)
    health_default_port: AtomicU16,
    /// 冷路径写侧串行锁:串行化 update_instances、reconfigure_health_check 与
    /// run_health_check 末尾写回 healthy_instances，防止跨字段原子写覆盖竞态。
    /// 绝不跨 `.await` 持有，也不影响热路径 `healthy_instances()`/`choose()` 的无锁读。
    write_lock: Mutex<()>,
}

impl ServiceLoadBalancer {
    pub fn new(
        service_name: String,
        initial_instances: Vec<ServiceInstance>,
        policy: LbPolicy,
        health_check_config: Option<&galax_common::HealthCheckConfig>,
    ) -> Self {
        let balancer = ArcSwap::from_pointee(BalancerHandle {
            policy,
            balancer: build_balancer(policy),
        });

        let (health_enabled, health_interval_secs, health_parallel, health_map, checker) =
            match health_check_config {
                Some(cfg) => {
                    // 初始状态置 Unknown:首轮探测结果直接定状态(阈值视为 1),
                    // 死实例 1 轮探测即剔除,不再需要攒满失败次数
                    let map: HashMap<String, Arc<HealthState>> = initial_instances
                        .iter()
                        .map(|inst| (inst.instance_id.clone(), Arc::new(HealthState::default())))
                        .collect();
                    let checker: Arc<dyn HealthCheck + Send + Sync> =
                        build_health_checker(cfg, &service_name);
                    (
                        AtomicBool::new(true),
                        AtomicU64::new(cfg.interval_secs),
                        AtomicBool::new(cfg.parallel),
                        Arc::new(map),
                        Some(checker),
                    )
                }
                None => (
                    AtomicBool::new(false),
                    AtomicU64::new(DEFAULT_HEALTH_INTERVAL_SECS),
                    AtomicBool::new(false),
                    Arc::new(HashMap::new()),
                    None,
                ),
            };
        // 初始兜底端口:与检查类型对齐(https → 443,其余 → 80)。
        // 无健康检查时默认 80(字段仅在有检查时被读取)。
        let default_port = if health_check_config.is_some_and(|c| c.check_type == "https") {
            443
        } else {
            80
        };

        let arc_instances: Vec<Arc<ServiceInstance>> =
            initial_instances.into_iter().map(Arc::new).collect();
        let healthy_instances = arc_instances.clone();
        let initial_backends = if health_enabled.load(Ordering::Relaxed) {
            build_health_backends(&arc_instances, default_port, None)
        } else {
            HashMap::new()
        };

        Self {
            service_name,
            instances: ArcSwap::new(Arc::new(arc_instances)),
            balancer,
            health_enabled,
            health_map: ArcSwap::new(health_map),
            last_health_check_at: Mutex::new(None),
            health_checker: Mutex::new(checker),
            health_interval_secs,
            health_parallel,
            check_in_progress: AtomicBool::new(false),
            healthy_snapshot: ArcSwap::from_pointee(LbSnapshot {
                version: 1,
                instances: Arc::new(healthy_instances),
            }),
            snapshot_seq: AtomicU64::new(1),
            health_backends: ArcSwap::new(Arc::new(initial_backends)),
            health_default_port: AtomicU16::new(default_port),
            write_lock: Mutex::new(()),
        }
    }

    pub fn all_instances(&self) -> Arc<Vec<Arc<ServiceInstance>>> {
        self.instances.load_full()
    }

    /// 服务名(日志与诊断用)。
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// 获取健康的实例列表。
    /// 当健康检查未配置时, 返回全部实例(行为不变)。
    pub fn healthy_instances(&self) -> Arc<Vec<Arc<ServiceInstance>>> {
        self.healthy_snapshot.load().instances.clone()
    }

    /// 原子更新健康实例快照并递增单调版本号。
    fn store_healthy_snapshot(&self, healthy: Vec<Arc<ServiceInstance>>) {
        let next_ver = self.snapshot_seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.healthy_snapshot.store(Arc::new(LbSnapshot {
            version: next_ver,
            instances: Arc::new(healthy),
        }));
    }

    /// 使用值语义列表刷新服务实例（供单测与手工更新复用）。
    pub fn update_instances(&self, new_instances: Vec<ServiceInstance>) {
        let arc_instances: Vec<Arc<ServiceInstance>> =
            new_instances.into_iter().map(Arc::new).collect();
        self.apply_arc_instances(arc_instances);
    }

    /// 使用不可变共享快照刷新服务实例（服务发现推送热路径，避免深拷贝）。
    pub fn update_instances_snapshot(&self, new_instances: &[Arc<ServiceInstance>]) {
        self.apply_arc_instances(new_instances.to_vec());
    }

    fn apply_arc_instances(&self, mut new_arc_instances: Vec<Arc<ServiceInstance>>) {
        let _write_guard = self.write_lock.lock();
        // 内容级 diff:推送与当前列表在「身份/ip/port/权重/metadata」上全等
        // (仅顺序或 active_conns 计数器不同)时直接跳过。
        let old_insts = self.all_instances();
        if new_arc_instances.len() == old_insts.len() {
            let old_by_id: HashMap<&str, &ServiceInstance> = old_insts
                .iter()
                .map(|i| (i.instance_id.as_str(), i.as_ref()))
                .collect();
            let unchanged = new_arc_instances.iter().all(|n| {
                old_by_id
                    .get(n.instance_id.as_str())
                    .is_some_and(|o| **o == **n)
            });
            if unchanged {
                log::debug!(
                    "服务 {} 的实例推送内容与当前一致,跳过整表重建 ({} 个实例)",
                    self.service_name,
                    new_arc_instances.len()
                );
                return;
            }
        }

        log::info!(
            "服务 {} 的实例列表已刷新，数量: {}",
            self.service_name,
            new_arc_instances.len()
        );

        // 迁移在途连接计数:复用已加载的 old_insts 快照，避免重复加载与重复扫描
        if !old_insts.is_empty() {
            let old_conns: HashMap<&str, &Arc<AtomicUsize>> = old_insts
                .iter()
                .map(|i| (i.instance_id.as_str(), &i.active_conns))
                .collect();
            for inst in &mut new_arc_instances {
                if let Some(old) = old_conns.get(inst.instance_id.as_str()) {
                    Arc::make_mut(inst).active_conns = (*old).clone();
                }
            }
        }

        if self.health_enabled.load(Ordering::Relaxed) {
            let old_health = self.health_map.load();
            let mut new_health = HashMap::with_capacity(new_arc_instances.len());
            for inst in &new_arc_instances {
                // Arc clone 共享同一 HealthState:实例刷新后连续计数与健康状态不丢失;
                // 新出现的实例走 unwrap_or_default 置 Unknown,首轮探测即定状态
                let state = old_health
                    .get(&inst.instance_id)
                    .cloned()
                    .unwrap_or_default();
                new_health.insert(inst.instance_id.clone(), state);
            }
            self.health_map.store(Arc::new(new_health));
            let old_backends = self.health_backends.load();
            let default_port = self.health_default_port.load(Ordering::Relaxed);
            let new_backends =
                build_health_backends(&new_arc_instances, default_port, Some(&old_backends));
            self.health_backends.store(Arc::new(new_backends));
        }

        let healthy = if self.health_enabled.load(Ordering::Relaxed) {
            self.filter_healthy(&new_arc_instances)
        } else {
            new_arc_instances.clone()
        };

        self.instances.store(Arc::new(new_arc_instances));
        self.store_healthy_snapshot(healthy);
    }

    pub fn choose(&self, candidates: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        self.balancer.load().balancer.choose(candidates)
    }

    /// 请求感知挑选实例，支持传入哈希键（如客户端 IP / 自定义请求头）。
    pub fn choose_with_key(
        &self,
        candidates: &[Arc<ServiceInstance>],
        key: Option<&[u8]>,
    ) -> Option<Arc<ServiceInstance>> {
        self.balancer
            .load()
            .balancer
            .choose_with_key(candidates, key)
    }

    /// 主路径零计算挑选：直接读取当前不可变健康快照并传入单调版本号，
    /// 避免每请求计算实例切片指纹与实例列表克隆。
    pub fn choose_primary_with_key(&self, key: Option<&[u8]>) -> Option<Arc<ServiceInstance>> {
        let snap = self.healthy_snapshot.load();
        if snap.instances.is_empty() {
            return None;
        }
        self.balancer
            .load()
            .balancer
            .choose_versioned(&snap.instances, key, Some(snap.version))
    }

    /// 获取当前生效的负载均衡策略。
    pub fn policy(&self) -> LbPolicy {
        self.balancer.load().policy
    }

    /// 当前策略是否需要在途请求数（`active_conns`）追踪。
    ///
    /// 仅 `LeastConnections` 与 `P2c` 依赖实时的节点连接数对比；其余策略（如
    /// `RoundRobin`、`Random`、`ConsistentHash` 等）无需追踪，热路径可完全跳过
    /// 原子计数加减，消除热点实例的缓存行乒乓开销。
    pub fn needs_conn_tracking(&self) -> bool {
        matches!(
            self.balancer.load().policy,
            LbPolicy::LeastConnections | LbPolicy::P2c
        )
    }

    /// 原位热更新负载均衡策略：仅在策略实际变更时原子替换算法实例，
    /// 保留实例列表、健康检查状态机、在途连接计数与注册中心订阅。
    pub fn reconfigure_policy(&self, policy: LbPolicy) -> bool {
        if self.balancer.load().policy == policy {
            return false;
        }
        let new_handle = BalancerHandle {
            policy,
            balancer: build_balancer(policy),
        };
        self.balancer.store(Arc::new(new_handle));
        true
    }

    /// 原位热更新健康检查配置，不驱逐 LB 实例，不丢失 LB 内部状态（轮询指针、连接计数等）。
    ///
    /// - 传入 `Some(config)` 时：构建新的健康检查器并原子替换，同时重置所有实例的健康状态，
    ///   使新配置从下一个检查周期生效。
    /// - 传入 `None` 时：禁用健康检查，所有实例视为健康。
    ///
    /// 并发安全：`run_health_check` 在进入时已 clone 出 checker，不跨 await 持有锁；
    /// 本方法获取锁后原子替换，已运行中的检查周期使用旧 checker 完成，下一轮自动使用新的。
    pub fn reconfigure_health_check(&self, config: Option<&galax_common::HealthCheckConfig>) {
        let _write_guard = self.write_lock.lock();
        match config {
            Some(cfg) => {
                let new_checker = build_health_checker(cfg, &self.service_name);

                // 保留旧健康状态(按 instance_id 复用),而非全量重置为 Unknown:
                // Unknown 被 ready() 视为可服务,全量重置会让已探明不健康的死实例
                // 在首个检查周期内继续接流量,与下方注释「首轮探测即剔除」自相矛盾。
                // 保留后死实例经 filter_healthy 立即剔除;新实例仍置 Unknown,
                // 首轮探测即定状态。语义与 update_instances 的迁移逻辑一致。
                let instances = self.all_instances();
                let old_health = self.health_map.load();
                let new_map: HashMap<String, Arc<HealthState>> = instances
                    .iter()
                    .map(|inst| {
                        let state = old_health
                            .get(&inst.instance_id)
                            .cloned()
                            .unwrap_or_default();
                        (inst.instance_id.clone(), state)
                    })
                    .collect();
                self.health_map.store(Arc::new(new_map));

                *self.health_checker.lock() = Some(new_checker);
                self.health_enabled.store(true, Ordering::Relaxed);
                self.health_interval_secs
                    .store(cfg.interval_secs, Ordering::Relaxed);
                self.health_parallel.store(cfg.parallel, Ordering::Relaxed);
                // 兜底端口随检查类型联动:https → 443,其余 → 80(见字段注释)
                let default_port = if cfg.check_type == "https" { 443 } else { 80 };
                self.health_default_port
                    .store(default_port, Ordering::Relaxed);
                let new_backends = build_health_backends(&instances, default_port, None);
                self.health_backends.store(Arc::new(new_backends));
                // 重置上次检查时刻:间隔从长改短(如 300s → 5s)时,旧时刻仍
                // 满足「距上次检查不足新间隔」,每轮 tick 都被跳过,新配置最长
                // 延迟一个旧间隔(如 5 分钟)才生效——期间死实例继续接流量。
                // 清零后下一个 tick 立即按新配置执行(检查自身有 check_in_progress
                // 防重叠,无并发风险)。
                *self.last_health_check_at.lock() = None;

                // 健康列表按保留后的状态过滤:死实例立即剔除,不进入流量
                self.store_healthy_snapshot(self.filter_healthy(&instances));

                log::info!(
                    "服务 [{}] 的健康检查配置已热更新（类型={}，间隔={}s）",
                    self.service_name,
                    cfg.check_type,
                    cfg.interval_secs
                );
            }
            None => {
                self.health_enabled.store(false, Ordering::Relaxed);
                *self.health_checker.lock() = None;
                self.health_backends.store(Arc::new(HashMap::new()));

                let instances = self.all_instances();
                self.store_healthy_snapshot((*instances).clone());
                log::info!("服务 [{}] 的健康检查已禁用", self.service_name);
            }
        }
    }

    /// 对当前所有实例执行一轮健康检查。
    ///
    /// 内部读取 health_interval_secs 和 health_parallel 配置，
    /// 自动跳过未到间隔的服务，自动决定串行或并发执行。
    pub async fn run_health_check(&self) {
        use pingora_load_balancing::Backend;
        use pingora_load_balancing::health_check::HealthCheck;

        let checker_opt = self.health_checker.lock().clone();
        let Some(checker) = checker_opt else { return };
        // 上一轮未完成(实例多/上游慢/并行 false)时跳过本轮,防止并发轮次对同一实例
        // 的 observe_health 读-改-写互相覆盖。guard 保证 panic 路径也能复位。
        if self.check_in_progress.swap(true, Ordering::AcqRel) {
            return;
        }
        struct CheckGuard<'a>(&'a AtomicBool);
        impl Drop for CheckGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = CheckGuard(&self.check_in_progress);

        // 按服务级间隔控制：未到时间则跳过本轮检查（单调时钟 Instant 防 NTP 调时影响）
        let now = std::time::Instant::now();
        let interval = Duration::from_secs(self.health_interval_secs.load(Ordering::Relaxed));
        {
            let mut last_guard = self.last_health_check_at.lock();
            if let Some(last) = *last_guard {
                if now.duration_since(last) < interval {
                    return;
                }
            }
            *last_guard = Some(now);
        }
        let instances = self.all_instances();
        let health_map = self.health_map.load_full();
        let backends = self.health_backends.load_full();

        async fn check_one(
            instance: &Arc<ServiceInstance>,
            checker: &(dyn HealthCheck + Send + Sync),
            state: Option<&HealthState>,
            prebuild_backend: Option<&Backend>,
            default_port: u16,
        ) -> bool {
            let port = if instance.port == 0 {
                default_port
            } else {
                instance.port
            };
            let backend = match prebuild_backend {
                Some(b) => b.clone(),
                None => {
                    if let Some(h) = state {
                        if h.observe_health(false, checker.health_threshold(false)) {
                            crate::metrics::HC_FAILURES.inc();
                            log::warn!(
                                "健康检查: 实例 [{}:{}] 地址格式错误,已标记不健康",
                                instance.ip,
                                port
                            );
                            return true;
                        }
                    }
                    return false;
                }
            };
            let errored = checker.check(&backend).await.err();
            if let Some(h) = state {
                // 探测前是否已探明不健康:首次探明健康(Unknown 态首探成功)不是
                // 「恢复」,HC_RECOVERIES 与「恢复健康」日志只对已知不健康后的
                // 翻转计数,否则指标系统性高估真实恢复量。
                let was_known_unhealthy = h.known_unhealthy();
                let threshold = checker.health_threshold(errored.is_none());
                if h.observe_health(errored.is_none(), threshold) {
                    let summary = format!(
                        "{}:{} (instance_id={})",
                        instance.ip, port, instance.instance_id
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

        let mut changed = false;
        let default_port = self.health_default_port.load(Ordering::Relaxed);

        if self.health_parallel.load(Ordering::Relaxed) {
            // try_current 而非 current:无 tokio runtime 的上下文(单元测试
            // 直接调用等)current() 会 panic,回落串行探测。
            match tokio::runtime::Handle::try_current() {
                Ok(_runtime) => {
                    // buffer_unordered(64) 替代「每实例 spawn + 信号量」:并发
                    // 探测收敛到固定水位 64,且**任务数**也收敛到并发水位——
                    // 旧实现实例成百上千时每轮 spawn 上千个 tokio 任务(栈与
                    // 调度开销),信号量只限制同时探测数不限制任务数;流式
                    // 驱动下任务在调用方协程内惰性执行,无每实例任务开销。
                    // 先收集 owned futures 再流式执行:map 闭包若直接喂给 stream,
                    // 借用链会触发 HRTB 编译错误。
                    use futures::stream::{StreamExt, iter};
                    let futures: Vec<_> = instances
                        .iter()
                        .map(|inst| {
                            let inst_clone = inst.clone();
                            // Arc clone 共享 map 中的同一 HealthState:并行分支的状态翻转
                            // 写回原对象,不再因 HealthState::clone 的独立 ArcSwap 而全部丢失
                            let state = health_map.get(&inst.instance_id).cloned();
                            let prebuilt = backends.get(&inst.instance_id).cloned();
                            let checker = checker.clone();
                            async move {
                                check_one(
                                    &inst_clone,
                                    &*checker,
                                    state.as_deref(),
                                    prebuilt.as_ref(),
                                    default_port,
                                )
                                .await
                            }
                        })
                        .collect();
                    let results: Vec<bool> = iter(futures).buffer_unordered(64).collect().await;
                    changed = results.iter().any(|r| *r);
                }
                Err(_) => {
                    for inst in instances.iter() {
                        let state = health_map.get(&inst.instance_id).map(Arc::as_ref);
                        let prebuilt = backends.get(&inst.instance_id);
                        if check_one(inst, &*checker, state, prebuilt, default_port).await {
                            changed = true;
                        }
                    }
                }
            }
        } else {
            for inst in instances.iter() {
                let state = health_map.get(&inst.instance_id).map(Arc::as_ref);
                let prebuilt = backends.get(&inst.instance_id);
                if check_one(inst, &*checker, state, prebuilt, default_port).await {
                    changed = true;
                }
            }
        }

        if changed {
            // 持冷路径写锁校验 health_enabled 并基于最新实例列表过滤写回:
            // 防止探测期间并发发生 update_instances 或 reconfigure_health_check(None) 后被旧结果覆盖。
            let _write_guard = self.write_lock.lock();
            if self.health_enabled.load(Ordering::Relaxed) {
                let healthy = self.filter_healthy(&self.all_instances());
                self.store_healthy_snapshot(healthy);
            }
        }
    }

    fn filter_healthy(&self, instances: &[Arc<ServiceInstance>]) -> Vec<Arc<ServiceInstance>> {
        let health_guard = self.health_map.load();
        instances
            .iter()
            .filter(|inst| {
                health_guard
                    .get(&inst.instance_id)
                    .map(|h| h.ready())
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }
}

/// 预构建实例的健康检查 `Backend` 映射，避免在每轮探测循环中重复格式化地址与构造。
fn build_health_backends(
    instances: &[Arc<ServiceInstance>],
    default_port: u16,
    prev: Option<&HashMap<String, pingora_load_balancing::Backend>>,
) -> HashMap<String, pingora_load_balancing::Backend> {
    use pingora_load_balancing::Backend;
    let mut map = HashMap::with_capacity(instances.len());
    for inst in instances {
        let port = if inst.port == 0 {
            default_port
        } else {
            inst.port
        };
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
    cfg: &galax_common::HealthCheckConfig,
) -> Arc<dyn HealthCheck + Send + Sync + 'static> {
    use pingora_load_balancing::health_check::TcpHealthCheck;
    let mut check = TcpHealthCheck::default();
    check.peer_template.options.connection_timeout = Some(timeout);
    check.consecutive_success = cfg.consecutive_success;
    check.consecutive_failure = cfg.consecutive_failure;
    Arc::new(check)
}

/// 根据配置构建 Pingora 的 HealthCheck 实现。
fn build_health_checker(
    cfg: &galax_common::HealthCheckConfig,
    service_name: &str,
) -> Arc<dyn HealthCheck + Send + Sync + 'static> {
    use pingora_http::RequestHeader;
    use pingora_load_balancing::health_check::HttpHealthCheck;

    let timeout = Duration::from_millis(cfg.timeout_ms);

    match cfg.check_type.as_str() {
        "tcp" => build_tcp_checker(timeout, cfg),
        "http" | "https" => {
            let tls = cfg.check_type == "https";
            // 覆盖默认请求路径:先构建 RequestHeader 并校验 Host 合法性，
            // 避免 Pingora 0.9.1 的 HttpHealthCheck::new 内部 append_header().unwrap() 对非法服务名 panic
            match RequestHeader::build("GET", cfg.path.as_bytes(), None) {
                Ok(mut req) => {
                    let host_for_check = if let Err(e) = req.append_header("Host", service_name) {
                        log::error!(
                            "健康检查 Host 请求头追加失败 [service='{}']: {:?}，回落使用 'localhost'",
                            service_name,
                            e
                        );
                        let _ = req.append_header("Host", "localhost");
                        "localhost"
                    } else {
                        service_name
                    };
                    let mut check = HttpHealthCheck::new(host_for_check, tls);
                    check.req = req;
                    // 覆盖阈值与超时
                    check.consecutive_success = cfg.consecutive_success;
                    check.consecutive_failure = cfg.consecutive_failure;
                    check.peer_template.options.connection_timeout = Some(timeout);
                    check.peer_template.options.read_timeout = Some(timeout);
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
        _ => {
            log::warn!(
                "未知健康检查类型 [type={}]，已回落到 TCP 健康检查",
                cfg.check_type
            );
            build_tcp_checker(timeout, cfg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::HealthCheckConfig;

    #[test]
    fn test_build_health_checker_invalid_service_name_fallback() {
        let cfg = HealthCheckConfig {
            check_type: "http".to_string(),
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            path: "/health".to_string(),
            parallel: false,
        };

        let invalid_service_name = "服务_invalid_名称_测试";

        let checker = build_health_checker(&cfg, invalid_service_name);
        assert_eq!(checker.health_threshold(true), 2);
        assert_eq!(checker.health_threshold(false), 3);
    }

    #[test]
    fn test_build_health_checker_invalid_path_fallback() {
        let cfg = HealthCheckConfig {
            check_type: "http".to_string(),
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
