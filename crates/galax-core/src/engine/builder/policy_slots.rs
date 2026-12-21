//! 策略槽位表：将服务运行策略与自定义路由超时编码为连续 `u32` 下标，消除热路径哈希查找。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use galax_lb::LoadBalancerRegistry;
use galax_model::{ServiceConfig, ServiceName, TimeoutConfig};

use super::super::{
    CompiledLbBinding, ProtocolPeerPolicies, RouteTimeoutSlot, ServiceRuntimePolicy, ServiceSlot,
};
use crate::proxy::retry::CompiledRetryPolicy;
use crate::proxy::timeout::GlobalTimeouts;

/// 路由超时槽位表触发紧凑重排的最小总槽位数阈值。
const COMPACT_MIN_SLOTS: usize = 1024;

/// 代际内不可变的紧凑策略槽位表（随 [`super::super::GatewayGeneration`] 原子发布）。
///
/// # 设计原理（Why）
/// 将服务策略与自定义路由超时从 `HashMap<String, _>` 改为按 `u32` 槽位索引的不可变切片，
/// 数据面 `CompiledRoute` 仅持有 8 字节槽位索引，彻底消灭请求路径上的哈希表计算与重复
/// `state.load()`；仅在服务/全局超时变更时 O(S + R_t) 重建紧凑切片，绝不重建百万级路由树。
///
/// 采用纯值语义 + `Arc` 快照替代跨代际共享 `Mutex`：锁外乐观编译在局部副本上完成槽位
/// 登记与清理，编译失败或并发回滚时直接丢弃局部副本，彻底消除状态污染；并在全量重建且
/// 空洞占比过高时支持槽位压缩（Compaction），防止长期运行内存单调膨胀。
#[derive(Clone, Default)]
pub(crate) struct PolicySlotTable {
    service_slots: ServiceSlotTable,
    /// 路由超时槽位表使用 Arc 写时复制：发现变更等仅新增服务槽位的场景克隆
    /// `PolicySlotTable` 时无需深拷贝全量路由超时规格表。
    route_timeout_slots: Arc<RouteTimeoutTable>,
}

#[derive(Clone, Default)]
struct ServiceSlotTable {
    slots_by_name: HashMap<String, ServiceSlot>,
    names_by_slot: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct RouteTimeoutSpec {
    service_slot: Option<ServiceSlot>,
    timeout: TimeoutConfig,
}

#[derive(Clone, Default)]
struct RouteTimeoutTable {
    slots_by_route_id: HashMap<Arc<str>, RouteTimeoutSlot>,
    specs: Vec<Option<RouteTimeoutSpec>>,
    /// 槽位内容版本号：仅在实际注册/更新/清空路由超时规格时递增，
    /// 供选择性重建判断是否可复用上一代预合并超时策略切片。
    revision: u64,
}

impl PolicySlotTable {
    /// 追加一个服务槽位。
    fn push_service_slot(&mut self, name: String) {
        let slot = ServiceSlot::new(self.service_slots.names_by_slot.len() as u32);
        self.service_slots.slots_by_name.insert(name.clone(), slot);
        self.service_slots.names_by_slot.push(name);
    }

    /// 为指定服务名分配或复用连续槽位句柄。
    pub(crate) fn register_service(&mut self, name: &str) -> ServiceSlot {
        if let Some(&slot) = self.service_slots.slots_by_name.get(name) {
            return slot;
        }
        let slot = ServiceSlot::new(self.service_slots.names_by_slot.len() as u32);
        self.push_service_slot(name.to_string());
        slot
    }

    /// 无锁查询已有服务名的槽位句柄（控制面与 MCP 无路由槽位回退专用）。
    pub(crate) fn service_slot(&self, name: &str) -> Option<ServiceSlot> {
        self.service_slots.slots_by_name.get(name).copied()
    }

    /// 返回当前已登记服务槽位总数。
    pub(crate) fn service_count(&self) -> usize {
        self.service_slots.names_by_slot.len()
    }

    /// 为携带 `route.timeout` 的路由注册或更新预合并超时槽位句柄。
    pub(crate) fn register_route_timeout(
        &mut self,
        route_id: &Arc<str>,
        service_slot: Option<ServiceSlot>,
        timeout: &TimeoutConfig,
    ) -> RouteTimeoutSlot {
        let spec = RouteTimeoutSpec {
            service_slot,
            timeout: timeout.clone(),
        };
        if let Some(&slot) = self.route_timeout_slots.slots_by_route_id.get(route_id) {
            if self
                .route_timeout_slots
                .specs
                .get(slot.index())
                .and_then(Option::as_ref)
                == Some(&spec)
            {
                return slot;
            }
            let table = Arc::make_mut(&mut self.route_timeout_slots);
            if let Some(entry) = table.specs.get_mut(slot.index()) {
                *entry = Some(spec);
                table.revision = table.revision.wrapping_add(1);
            }
            return slot;
        }
        let table = Arc::make_mut(&mut self.route_timeout_slots);
        let slot = RouteTimeoutSlot::new(table.specs.len() as u32);
        table.specs.push(Some(spec));
        table.slots_by_route_id.insert(Arc::clone(route_id), slot);
        table.revision = table.revision.wrapping_add(1);
        slot
    }

    /// 当路由删除或清空 `route.timeout` 时置空对应超时槽位。
    pub(crate) fn clear_route_timeout(&mut self, route_id: &str) {
        let Some(&slot) = self.route_timeout_slots.slots_by_route_id.get(route_id) else {
            return;
        };
        if self
            .route_timeout_slots
            .specs
            .get(slot.index())
            .is_none_or(Option::is_none)
        {
            return;
        }
        let table = Arc::make_mut(&mut self.route_timeout_slots);
        if let Some(entry) = table.specs.get_mut(slot.index()) {
            *entry = None;
            table.revision = table.revision.wrapping_add(1);
        }
    }

    /// 返回路由超时槽位内容版本号，用于判断预合并超时策略切片能否跨代际复用。
    pub(crate) fn route_timeout_revision(&self) -> u64 {
        self.route_timeout_slots.revision
    }

    /// 返回当前已分配路由超时槽位总数。
    pub(crate) fn route_timeout_count(&self) -> usize {
        self.route_timeout_slots.specs.len()
    }

    /// 判断超时槽位空洞是否超过压缩阈值（总槽位 > 1024 且空洞占比 > 50%）。
    pub(crate) fn should_compact(&self) -> bool {
        let total = self.route_timeout_slots.specs.len();
        if total <= COMPACT_MIN_SLOTS {
            return false;
        }
        let empty = self
            .route_timeout_slots
            .specs
            .iter()
            .filter(|spec| spec.is_none())
            .count();
        empty.saturating_mul(2) > total
    }

    /// 综合判断路由超时槽位与服务槽位是否均需触发紧凑重排（防止高频增删服务名导致槽位表只增不减）。
    pub(crate) fn should_compact_for(
        &self,
        services: &BTreeMap<String, ServiceConfig>,
        discovered: &HashSet<ServiceName>,
    ) -> bool {
        if self.should_compact() {
            return true;
        }
        let total_services = self.service_slots.names_by_slot.len();
        if total_services <= COMPACT_MIN_SLOTS {
            return false;
        }
        let active_count = self
            .service_slots
            .names_by_slot
            .iter()
            .filter(|name| {
                services.contains_key(name.as_str()) || discovered.contains(name.as_str())
            })
            .count();
        active_count.saturating_mul(2) < total_services
    }

    /// 确保配置服务与发现服务均已登记槽位，并构建与槽位号严格对齐的密集 [`ServiceRuntimePolicy`] 切片。
    /// 确保配置服务与发现服务均已登记连续槽位（不重建策略切片）。
    pub(crate) fn ensure_service_slots(
        &mut self,
        services: &BTreeMap<String, ServiceConfig>,
        discovered: &HashSet<ServiceName>,
    ) {
        for name in services.keys() {
            if !self.service_slots.slots_by_name.contains_key(name.as_str()) {
                self.push_service_slot(name.clone());
            }
        }
        for svc in discovered {
            if !self.service_slots.slots_by_name.contains_key(svc.as_str()) {
                self.push_service_slot(svc.as_str().to_string());
            }
        }
    }

    pub(crate) fn ensure_and_build_service_policies(
        &mut self,
        services: &BTreeMap<String, ServiceConfig>,
        discovered: &HashSet<ServiceName>,
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
    ) -> anyhow::Result<Arc<[ServiceRuntimePolicy]>> {
        self.ensure_service_slots(services, discovered);
        self.build_service_policies_readonly(services, lb_registry, global_timeouts)
    }

    /// 仅补建新增服务槽位的策略，复用前置代际已有槽位策略切片。
    ///
    /// 服务发现只追加新发现服务槽位，不改写既有槽位的服务配置与超时，因此无需每轮
    /// 为全量已登记服务重建 LB 绑定与三协议超时。若前置策略长度与现有槽位数不匹配
    /// 则安全回退为全量构建。
    pub(crate) fn extend_service_policies(
        &mut self,
        services: &BTreeMap<String, ServiceConfig>,
        discovered: &HashSet<ServiceName>,
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
        previous: &[ServiceRuntimePolicy],
    ) -> anyhow::Result<Arc<[ServiceRuntimePolicy]>> {
        self.ensure_service_slots(services, discovered);
        let names = &self.service_slots.names_by_slot;
        if previous.len() > names.len() {
            return self.build_service_policies_readonly(services, lb_registry, global_timeouts);
        }
        let mut policies = Vec::with_capacity(names.len());
        for (slot, previous_policy) in previous.iter().enumerate() {
            let name = names.get(slot).map(String::as_str).unwrap_or_default();
            // 新代际重新播种绑定单元，防止复用上一代已回收或已关闭 LB 的陈旧引用
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding::new(previous_policy.lb.policy, lb_registry.get_ready(name)),
                timeout: previous_policy.timeout.clone(),
                peer_policies: previous_policy.peer_policies.clone(),
                retry_policy: previous_policy.retry_policy.clone(),
                upstream_tls: previous_policy.upstream_tls.clone(),
            });
        }
        for name in names.iter().skip(previous.len()) {
            let cfg = services.get(name.as_str());
            let timeout = cfg.and_then(|c| c.timeout.as_ref());
            let policy = cfg.map(|c| c.lb_policy).unwrap_or_default();
            let retry_policy = cfg
                .and_then(|c| c.retry.as_ref())
                .map(CompiledRetryPolicy::from_config);
            let upstream_tls = compile_service_upstream_tls(name, cfg)?;
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding::new(policy, lb_registry.get_ready(name)),
                timeout: timeout.cloned(),
                peer_policies: ProtocolPeerPolicies::from_timeouts(None, timeout, global_timeouts),
                retry_policy,
                upstream_tls,
            });
        }
        Ok(policies.into())
    }

    /// 只读构建与当前已登记槽位对齐的 [`ServiceRuntimePolicy`] 切片（不新增槽位）。
    pub(crate) fn build_service_policies_readonly(
        &self,
        services: &BTreeMap<String, ServiceConfig>,
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
    ) -> anyhow::Result<Arc<[ServiceRuntimePolicy]>> {
        let names = &self.service_slots.names_by_slot;
        let mut policies = Vec::with_capacity(names.len());
        for name in names {
            let cfg = services.get(name.as_str());
            let timeout = cfg.and_then(|c| c.timeout.as_ref());
            let policy = cfg.map(|c| c.lb_policy).unwrap_or_default();
            let retry_policy = cfg
                .and_then(|c| c.retry.as_ref())
                .map(CompiledRetryPolicy::from_config);
            let upstream_tls = compile_service_upstream_tls(name, cfg)?;
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding::new(policy, lb_registry.get_ready(name)),
                timeout: timeout.cloned(),
                peer_policies: ProtocolPeerPolicies::from_timeouts(None, timeout, global_timeouts),
                retry_policy,
                upstream_tls,
            });
        }
        Ok(policies.into())
    }

    /// 仅按新的全局超时基线重算各服务三协议 Peer 策略并重新播种 LB 绑定。
    ///
    /// 直接复用上一代已编译的 `retry_policy` 与 `upstream_tls`，避免全局超时热更新重复读取磁盘证书文件。
    pub(crate) fn rebuild_service_policies_with_timeouts(
        &self,
        previous: &[ServiceRuntimePolicy],
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
    ) -> Arc<[ServiceRuntimePolicy]> {
        let names = &self.service_slots.names_by_slot;
        let mut policies = Vec::with_capacity(previous.len());
        for (slot, previous_policy) in previous.iter().enumerate() {
            let name = names.get(slot).map(String::as_str).unwrap_or_default();
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding::new(previous_policy.lb.policy, lb_registry.get_ready(name)),
                timeout: previous_policy.timeout.clone(),
                peer_policies: ProtocolPeerPolicies::from_timeouts(
                    None,
                    previous_policy.timeout.as_ref(),
                    global_timeouts,
                ),
                retry_policy: previous_policy.retry_policy.clone(),
                upstream_tls: previous_policy.upstream_tls.clone(),
            });
        }
        policies.into()
    }

    /// 复用上一代服务超时与协议预计算策略，但重新创建并播种 LB 绑定单元。
    ///
    /// # 设计原理（Why）
    /// 仅路由或插件发生变更时无需重算全量 Peer 超时策略；但若直接克隆上一代的
    /// `OnceLock` 绑定单元，会在服务被 GC 回收再重建后继续持有陈旧 LB。此处仅重置
    /// LB 绑定单元并从注册表当前就绪缓存播种，成本为 O(S) 且只发生在控制面重建。
    pub(crate) fn refresh_service_policy_bindings(
        &self,
        previous: &[ServiceRuntimePolicy],
        lb_registry: &LoadBalancerRegistry,
    ) -> Arc<[ServiceRuntimePolicy]> {
        let names = &self.service_slots.names_by_slot;
        let mut policies = Vec::with_capacity(previous.len());
        for (slot, previous_policy) in previous.iter().enumerate() {
            let name = names.get(slot).map(String::as_str).unwrap_or_default();
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding::new(previous_policy.lb.policy, lb_registry.get_ready(name)),
                timeout: previous_policy.timeout.clone(),
                peer_policies: previous_policy.peer_policies.clone(),
                retry_policy: previous_policy.retry_policy.clone(),
                upstream_tls: previous_policy.upstream_tls.clone(),
            });
        }
        policies.into()
    }

    /// 预合并所有自定义 `route.timeout` 槽位的三协议 Peer 策略（零路径重编热更新支撑）。
    pub(crate) fn build_route_timeout_policies(
        &self,
        service_policies: &[ServiceRuntimePolicy],
        global_timeouts: &GlobalTimeouts,
    ) -> Arc<[ProtocolPeerPolicies]> {
        let specs = &self.route_timeout_slots.specs;
        if specs.is_empty() {
            return Arc::from([]);
        }
        let fallback = ProtocolPeerPolicies::from_global(global_timeouts);
        let mut out = Vec::with_capacity(specs.len());
        for spec_opt in specs {
            match spec_opt {
                Some(spec) => {
                    let svc_timeout = spec
                        .service_slot
                        .and_then(|s| service_policies.get(s.index()))
                        .and_then(|p| p.timeout.as_ref());
                    out.push(ProtocolPeerPolicies::from_timeouts(
                        Some(&spec.timeout),
                        svc_timeout,
                        global_timeouts,
                    ));
                }
                None => out.push(fallback.clone()),
            }
        }
        out.into()
    }
}

/// 预编译服务级上游 TLS / mTLS 凭据。
///
/// # 设计原理（Why）
/// 上游 mTLS 属于安全边界配置：若证书文件缺失或 PEM 解析失败，必须向上抛出错误阻断
/// 本次配置提交并保留上一代可用快照，严禁静默降级为无双向认证的普通 TLS。
fn compile_service_upstream_tls(
    name: &str,
    cfg: Option<&ServiceConfig>,
) -> anyhow::Result<Option<crate::engine::generation::CompiledUpstreamTls>> {
    let Some(tls_cfg) = cfg.and_then(|c| c.upstream_tls.as_ref()) else {
        return Ok(None);
    };
    crate::engine::generation::CompiledUpstreamTls::from_config(name, tls_cfg).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::UpstreamTlsConfig;

    #[test]
    fn invalid_upstream_mtls_cert_fails_policy_build_instead_of_silent_downgrade() {
        let mut services = BTreeMap::new();
        services.insert(
            "secure-svc".to_string(),
            ServiceConfig {
                upstream_tls: Some(UpstreamTlsConfig {
                    client_cert: Some("/nonexistent/galax-client.crt".to_string()),
                    client_key: Some("/nonexistent/galax-client.key".to_string()),
                    ca_cert: None,
                    verify_cert: true,
                    verify_hostname: true,
                }),
                ..Default::default()
            },
        );
        let mut slots = PolicySlotTable::default();
        let lb_registry = LoadBalancerRegistry::default();
        let global_timeouts = GlobalTimeouts::from_config(&TimeoutConfig::default());
        let err = slots
            .ensure_and_build_service_policies(
                &services,
                &HashSet::new(),
                &lb_registry,
                &global_timeouts,
            )
            .err()
            .expect("损坏或缺失的上游 mTLS 证书必须阻断策略构建，不得静默降级");
        assert!(
            err.to_string().contains("secure-svc"),
            "错误信息必须附带服务名上下文: {err}"
        );
    }

    #[test]
    fn service_slots_trigger_independent_compaction_when_stale() {
        let mut slots = PolicySlotTable::default();
        let mut services = BTreeMap::new();
        for idx in 0..1050 {
            let name = format!("ephemeral-svc-{idx}");
            slots.register_service(&name);
            if idx < 100 {
                services.insert(name, ServiceConfig::default());
            }
        }
        assert!(
            !slots.should_compact(),
            "路由超时槽位为空时旧检查不会触发压缩"
        );
        assert!(
            slots.should_compact_for(&services, &HashSet::new()),
            "服务槽位过期占比超过 50% 且总数 > 1024 时必须触发独立紧凑重排"
        );
    }
}
