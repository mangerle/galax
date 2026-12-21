//! 代际级服务策略、强类型槽位句柄、负载均衡绑定与三协议超时策略快照。

use std::sync::{Arc, OnceLock};

use galax_lb::ServiceLoadBalancer;
use galax_model::{LbPolicy, TimeoutConfig, UpstreamProtocol};

use crate::engine::builder::PolicySlotTable;
use crate::engine::upstream_tls::CompiledUpstreamTls;
use crate::proxy::retry::CompiledRetryPolicy;
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

pub(crate) use crate::engine::upstream_tls::CompiledUpstreamTls as UpstreamTlsConfig;

/// 单个运行代际固定的负载均衡绑定。
///
/// 策略在快照编译时固化，后续基准策略热更新不会改变旧代际的选择语义；LB 实例本身仍
/// 跨代际共享节点、健康状态和连接计数，避免热更新破坏基础设施运行态。
///
/// # 设计原理（Why）
/// 首次请求触发 LB 懒加载时，当前代际快照已经发布，无法直接改写 [`CompiledLbBinding`]；
/// 将 LB 句柄放入该代际绑定的 `OnceLock` 单元后，慢路径解析结果可原地写回，
/// 后续请求直接 `OnceLock::get()` 零原子写借用，避免每次请求都进入注册表异步查找路径。
/// 每代策略重建时按注册表当前就绪实例重新播种新单元，防止代际复用陈旧或已回收的 LB 引用。
///
/// # 代价与局限（Trade-offs）
/// `OnceLock` 仅支持单次写入：若某服务的发现 watch 在当前代际存活期间异常关闭并由注册表
/// 重建新 LB，当前代际内无法覆盖已写入的旧 `OnceLock`，该服务会先安全退化到慢路径
/// （查注册表获取新 LB）直到下一次代际重建重新播种；以此换取热路径 `active_lb()` 直接
/// 返回零守卫 `&ServiceLoadBalancer` 引用。
#[derive(Clone)]
pub struct CompiledLbBinding {
    pub(crate) lb: Arc<OnceLock<Arc<ServiceLoadBalancer>>>,
    pub policy: LbPolicy,
}

impl CompiledLbBinding {
    /// 按代际固定策略创建绑定单元，并用当前注册表已就绪的 LB 预填充（若存在）。
    pub(crate) fn new(policy: LbPolicy, prebound: Option<Arc<ServiceLoadBalancer>>) -> Self {
        let cell = OnceLock::new();
        if let Some(lb) = prebound {
            let _ = cell.set(lb);
        }
        Self {
            lb: Arc::new(cell),
            policy,
        }
    }

    /// 读取已绑定的 LB（未初始化或已关闭时由调用方走慢路径处理）。
    #[inline]
    pub(crate) fn prebound(&self) -> Option<&Arc<ServiceLoadBalancer>> {
        self.lb.get()
    }

    /// 将懒加载得到的 LB 写入共享绑定单元；并发首请求仅保留首个写入结果。
    #[inline]
    pub(crate) fn bind(&self, lb: Arc<ServiceLoadBalancer>) {
        let _ = self.lb.get_or_init(|| lb);
    }
}

/// 强类型服务运行时策略槽位句柄（编译期隔离于 [`RouteTimeoutSlot`]，杜绝裸 `u32` 错槽传参）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceSlot(u32);

impl ServiceSlot {
    #[inline]
    pub(crate) const fn new(index: u32) -> Self {
        Self(index)
    }

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// 强类型路由级预合并超时槽位句柄（编译期隔离于 [`ServiceSlot`]，杜绝裸 `u32` 错槽传参）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RouteTimeoutSlot(u32);

impl RouteTimeoutSlot {
    #[inline]
    pub(crate) const fn new(index: u32) -> Self {
        Self(index)
    }

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// 单个服务在当前运行代际的编译期运行时策略（LB 绑定、服务超时与三协议预计算策略）。
///
/// 与 `RouteRegistry<CompiledRoute>` 正交存储，使服务超时、LB 策略或全局超时变更
/// 可在亚毫秒内完成快照切换，无需克隆或重建显式路由注册表。
#[derive(Clone)]
pub(crate) struct ServiceRuntimePolicy {
    pub(crate) lb: CompiledLbBinding,
    pub(crate) timeout: Option<TimeoutConfig>,
    pub(crate) peer_policies: ProtocolPeerPolicies,
    pub(crate) retry_policy: Option<CompiledRetryPolicy>,
    pub(crate) upstream_tls: Option<CompiledUpstreamTls>,
}

impl ServiceRuntimePolicy {
    /// 按协议和 WebSocket 标识返回零拷贝的预计算 Peer 策略引用。
    #[inline]
    pub(crate) fn peer_policy_for(
        &self,
        protocol: UpstreamProtocol,
        is_ws: bool,
    ) -> &PrecomputedPeerPolicy {
        self.peer_policies.for_protocol(protocol, is_ws)
    }
}

/// 三协议（HTTP/1.x、HTTP/2、WebSocket）预计算 Peer 策略集合。
///
/// 统一复用于全局默认策略、单服务运行时策略以及带 `route.timeout` 的预合并路由策略。
#[derive(Clone)]
pub(crate) struct ProtocolPeerPolicies {
    pub(crate) http: PrecomputedPeerPolicy,
    pub(crate) h2: PrecomputedPeerPolicy,
    pub(crate) ws: PrecomputedPeerPolicy,
}

impl ProtocolPeerPolicies {
    /// 基于「路由级 > 服务级 > 全局基线」预计算三协议 Peer 策略。
    pub(crate) fn from_timeouts(
        route_timeout: Option<&TimeoutConfig>,
        service_timeout: Option<&TimeoutConfig>,
        global: &GlobalTimeouts,
    ) -> Self {
        Self {
            http: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::Http,
                route_timeout,
                service_timeout,
                false,
                global,
            ),
            h2: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::Http2,
                route_timeout,
                service_timeout,
                false,
                global,
            ),
            ws: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::WebSocket,
                route_timeout,
                service_timeout,
                true,
                global,
            ),
        }
    }

    pub(crate) fn from_global(global: &GlobalTimeouts) -> Self {
        Self::from_timeouts(None, None, global)
    }

    #[inline]
    pub(crate) fn for_protocol(
        &self,
        protocol: UpstreamProtocol,
        is_ws: bool,
    ) -> &PrecomputedPeerPolicy {
        if is_ws {
            &self.ws
        } else if protocol == UpstreamProtocol::Http2 {
            &self.h2
        } else {
            &self.http
        }
    }
}

/// 全局超时基线下的三协议默认 Peer 策略类型别名。
pub(crate) type DefaultPeerPolicies = ProtocolPeerPolicies;

/// 策略子快照：服务槽位表、服务运行时策略切片、路由级超时策略与全局超时基线。
///
/// # 不变式（Invariants）
/// - `service_policies.len() == slots.service_count()`
/// - `route_timeout_policies.len() == slots.route_timeout_count()`
/// - `route_timeout_policies` 已基于 `slots`、`service_policies` 与 `global_timeouts` 预合并
///
/// 构造器通过 `debug_assert!` 在调试构建期捕获槽位与切片错位，生产路径保持零开销。
#[derive(Clone)]
pub(crate) struct PolicySnapshot {
    /// 本代际不可变的服务与自定义路由超时槽位表（随代际原子发布，无锁查询且天然支持编译失败回滚）。
    pub(crate) slots: Arc<PolicySlotTable>,
    /// 按永久 `service_slot` 连续切片索引的编译期运行时策略（LB 绑定与三协议预计算超时），与路由树正交解耦
    pub(crate) service_policies: Arc<[ServiceRuntimePolicy]>,
    /// 按永久 `timeout_slot` 连续切片索引的路由级覆盖超时预合并策略
    pub(crate) route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
    /// 全局默认三协议 Peer 策略快照
    pub(crate) default_peer_policies: DefaultPeerPolicies,
    /// 与当前路由快照同版本的全局超时基线
    pub(crate) global_timeouts: GlobalTimeouts,
}

impl PolicySnapshot {
    /// 构造策略子快照并校验槽位与策略切片长度对齐。
    pub(crate) fn new(
        slots: Arc<PolicySlotTable>,
        service_policies: Arc<[ServiceRuntimePolicy]>,
        route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
        default_peer_policies: DefaultPeerPolicies,
        global_timeouts: GlobalTimeouts,
    ) -> Self {
        debug_assert_eq!(
            slots.service_count(),
            service_policies.len(),
            "服务槽位总数必须与服务策略切片长度一致"
        );
        debug_assert_eq!(
            slots.route_timeout_count(),
            route_timeout_policies.len(),
            "路由超时槽位总数必须与预合并超时策略切片长度一致"
        );
        Self {
            slots,
            service_policies,
            route_timeout_policies,
            default_peer_policies,
            global_timeouts,
        }
    }
}
