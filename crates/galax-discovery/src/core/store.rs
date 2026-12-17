use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::ServiceInstance;
use crate::client::InstanceSnapshot;

/// 服务名到实例快照的权威内存缓存。
pub(crate) type SnapshotMap = HashMap<String, InstanceSnapshot>;

/// 将原始实例列表封装为共享只读快照，并按 `instance_id` 去重。
///
/// 重复实例会直接进入负载均衡节点列表，并以相同 `instance_id` 争用健康检查、
/// 异常点等以 ID 为键的运行时状态，因此在快照入口统一消除。保留首次出现的
/// 实例，重复项记录告警，便于发现上游注册中心或静态配置的数据问题。
///
/// # 性能权衡
/// 正常 Nacos/DNS/Eureka 推送中实例 ID 几乎全部唯一，先以借用的 `&str` 集合做一次
/// 无分配唯一性检查：全唯一时直接把实例包装为 `Arc` 返回，省去每个实例的
/// `instance_id` 字符串克隆；仅发现重复时才回退到完整去重路径并输出告警。
pub(crate) fn to_snapshot(instances: Vec<ServiceInstance>) -> InstanceSnapshot {
    let all_unique = {
        let mut seen = HashSet::with_capacity(instances.len());
        instances
            .iter()
            .all(|instance| seen.insert(instance.instance_id.as_str()))
    };
    if all_unique {
        return instances
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();
    }

    let mut seen = HashSet::with_capacity(instances.len());
    let mut unique = Vec::with_capacity(instances.len());
    for instance in instances {
        if !seen.insert(instance.instance_id.clone()) {
            log::warn!(
                "服务发现实例 ID 重复，已忽略: service={}, instance_id={}",
                instance.service_name,
                instance.instance_id
            );
            continue;
        }
        unique.push(Arc::new(instance));
    }
    unique.into()
}

/// 将多服务原始实例表批量转换为只读快照映射。
pub(crate) fn into_snapshot_map(raw: HashMap<String, Vec<ServiceInstance>>) -> SnapshotMap {
    raw.into_iter()
        .map(|(service, instances)| (service, to_snapshot(instances)))
        .collect()
}

/// 发现源权威快照仓库。
///
/// # 设计原理（Why）
/// 所有快照型发现源（Static、DNS、Eureka）共享同一套「提交缓存 + 计算差异 +
/// 只向变化服务广播」逻辑，避免每个源各自手写实例比较与推送过滤。读路径通过
/// `ArcSwap` 零等待加载；写路径由短临界区 [`write_lock`](Self::write_lock) 串行化，
/// 保证「比较旧快照 → 安装新快照」不会与其他写者交错。
///
/// # 权衡
/// 实例比较采用全字段指纹（含 metadata 与 sni_host）的多重集合计数，比只比较
/// `instance_id` 更严格，可在权重、元数据或 SNI 变化时正确触发下游刷新，同时
/// 不会因重复实例被集合去重而误判为未变化；代价是每次写路径需要构造指纹计数
/// 映射，但发现源刷新属于低频路径。
pub(crate) struct SnapshotStore {
    map: ArcSwap<SnapshotMap>,
    write_lock: Mutex<()>,
}

impl SnapshotStore {
    /// 以初始实例表构造快照仓库。
    pub(crate) fn new(raw: HashMap<String, Vec<ServiceInstance>>) -> Self {
        Self {
            map: ArcSwap::from_pointee(into_snapshot_map(raw)),
            write_lock: Mutex::new(()),
        }
    }

    /// 构造空快照仓库。
    pub(crate) fn empty() -> Self {
        Self {
            map: ArcSwap::from_pointee(SnapshotMap::new()),
            write_lock: Mutex::new(()),
        }
    }

    /// 读取指定服务的快照；不存在时返回空快照。
    pub(crate) fn snapshot_for(&self, service_name: &str) -> InstanceSnapshot {
        self.map
            .load()
            .get(service_name)
            .cloned()
            .unwrap_or_else(|| Arc::from([]))
    }

    /// 读取指定服务的实例列表（深拷贝 `ServiceInstance`）。
    pub(crate) fn get_instances(&self, service_name: &str) -> Vec<ServiceInstance> {
        self.map
            .load()
            .get(service_name)
            .map(|snapshot| {
                snapshot
                    .iter()
                    .map(|instance| (**instance).clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 返回当前缓存的全量服务名。
    pub(crate) fn services(&self) -> Vec<String> {
        self.map.load().keys().cloned().collect()
    }

    /// 是否尚未缓存任何服务。
    pub(crate) fn is_empty(&self) -> bool {
        self.map.load().is_empty()
    }

    /// 全量替换实例表，并返回需要广播的服务名列表。
    ///
    /// 未变化的服务会复用旧快照 `Arc`；被移除的服务会进入返回列表，使其活跃
    /// 订阅者收到空快照并清空负载均衡池。
    pub(crate) fn apply_all(&self, raw: HashMap<String, Vec<ServiceInstance>>) -> Vec<String> {
        let _guard = self.write_lock.lock();
        let current = self.map.load();
        // 快路径：无变更时零 HashMap 分配与零 Arc/String 克隆直接短路返回
        if raw.len() == current.len()
            && raw.iter().all(|(service_name, instances)| {
                current
                    .get(service_name)
                    .is_some_and(|old| instances_equal_raw(old, instances))
            })
        {
            return Vec::new();
        }

        let mut changed = Vec::new();
        let mut next = HashMap::with_capacity(raw.len().max(current.len()));

        for (service_name, instances) in raw {
            match current.get(&service_name) {
                Some(old) if instances_equal_raw(old, &instances) => {
                    next.insert(service_name, old.clone());
                }
                _ => {
                    changed.push(service_name.clone());
                    next.insert(service_name, to_snapshot(instances));
                }
            }
        }

        for service_name in current.keys() {
            if !next.contains_key(service_name) {
                changed.push(service_name.clone());
            }
        }

        if !changed.is_empty() {
            self.map.store(Arc::new(next));
        }
        changed
    }
}

/// 实例内容指纹：覆盖全部可影响负载均衡与转发行为的字段。
type InstanceFingerprint<'a> = (
    &'a str,
    &'a str,
    u16,
    u32,
    Vec<(&'a str, &'a str)>,
    Option<&'a str>,
);

/// 判断旧快照与原始实例列表是否等价（顺序无关，重复次数敏感）。
fn instances_equal_raw(old: &[Arc<ServiceInstance>], new: &[ServiceInstance]) -> bool {
    if old.len() != new.len() {
        return false;
    }
    if old.iter().zip(new.iter()).all(|(a, b)| a.as_ref() == b) {
        return true;
    }
    fingerprint_counts(old.iter().map(|instance| instance.as_ref()))
        == fingerprint_counts(new.iter())
}

/// 判断两个共享快照是否等价（顺序无关，重复次数敏感）。
pub(crate) fn snapshots_equivalent(left: &InstanceSnapshot, right: &InstanceSnapshot) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if left
        .iter()
        .zip(right.iter())
        .all(|(a, b)| Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref())
    {
        return true;
    }
    fingerprint_counts(left.iter().map(|instance| instance.as_ref()))
        == fingerprint_counts(right.iter().map(|instance| instance.as_ref()))
}

/// 仅在快照内容实际变化时更新并唤醒 `watch` 接收端。
///
/// 返回值表示是否发生修改。所有快照广播路径统一走该入口，避免上游重复推送
/// 导致负载均衡器无意义重建。
pub(crate) fn send_snapshot_if_changed(
    tx: &watch::Sender<InstanceSnapshot>,
    snapshot: InstanceSnapshot,
) -> bool {
    tx.send_if_modified(|current| {
        if snapshots_equivalent(current, &snapshot) {
            return false;
        }
        *current = snapshot.clone();
        true
    })
}

/// 构造实例指纹计数；`metadata` 排序后参与比较，消除 HashMap 迭代顺序影响。
fn fingerprint_counts<'a>(
    instances: impl Iterator<Item = &'a ServiceInstance>,
) -> HashMap<InstanceFingerprint<'a>, usize> {
    let mut counts = HashMap::new();
    for instance in instances {
        let mut metadata: Vec<(&str, &str)> = instance
            .metadata
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        metadata.sort_unstable();
        let fingerprint = (
            instance.instance_id.as_str(),
            instance.ip.as_str(),
            instance.port,
            instance.weight,
            metadata,
            instance.sni_host.as_deref(),
        );
        *counts.entry(fingerprint).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: &str, ip: &str, port: u16, weight: u32) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "order".to_string(),
            ip: ip.to_string(),
            port,
            metadata: HashMap::new(),
            weight,
            sni_host: None,
        }
    }

    fn raw_one() -> HashMap<String, Vec<ServiceInstance>> {
        let mut map = HashMap::new();
        map.insert(
            "order".to_string(),
            vec![instance("1", "10.0.0.1", 8080, 100)],
        );
        map
    }

    #[test]
    fn apply_all_reuses_unchanged_snapshot_and_reports_no_change() {
        let store = SnapshotStore::new(raw_one());
        let before = store.snapshot_for("order");

        let changed = store.apply_all(raw_one());
        let after = store.snapshot_for("order");

        assert!(changed.is_empty(), "内容相同不应产生变化服务");
        assert!(Arc::ptr_eq(&before, &after), "未变化服务必须复用旧快照 Arc");
    }

    #[test]
    fn apply_all_detects_weight_metadata_and_sni_changes() {
        let store = SnapshotStore::new(raw_one());

        let mut changed_raw = raw_one();
        changed_raw
            .get_mut("order")
            .expect("测试数据必须存在")
            .push(instance("2", "10.0.0.2", 8080, 100));
        assert_eq!(store.apply_all(changed_raw), vec!["order".to_string()]);

        let mut weighted = raw_one();
        weighted.get_mut("order").expect("测试数据必须存在")[0].weight = 50;
        assert_eq!(store.apply_all(weighted), vec!["order".to_string()]);

        let mut metadata_changed = raw_one();
        metadata_changed.get_mut("order").expect("测试数据必须存在")[0]
            .metadata
            .insert("version".to_string(), "v2".to_string());
        assert_eq!(store.apply_all(metadata_changed), vec!["order".to_string()]);

        let mut sni_changed = raw_one();
        sni_changed.get_mut("order").expect("测试数据必须存在")[0].sni_host =
            Some("order.example.com".to_string());
        assert_eq!(store.apply_all(sni_changed), vec!["order".to_string()]);
    }

    #[test]
    fn apply_all_reports_removed_service_and_clears_snapshot() {
        let store = SnapshotStore::new(raw_one());
        let changed = store.apply_all(HashMap::new());

        assert_eq!(changed, vec!["order".to_string()]);
        assert!(
            store.snapshot_for("order").is_empty(),
            "被移除服务应返回空快照"
        );
    }

    #[test]
    fn to_snapshot_deduplicates_by_instance_id() {
        let snapshot = to_snapshot(vec![
            instance("1", "10.0.0.1", 8080, 100),
            instance("1", "10.0.0.2", 8081, 200),
        ]);
        assert_eq!(snapshot.len(), 1, "重复 instance_id 必须只保留首个实例");
        assert_eq!(snapshot[0].ip, "10.0.0.1");
    }

    #[test]
    fn snapshots_equivalent_tracks_duplicate_multiplicity() {
        let a = Arc::new(instance("1", "10.0.0.1", 8080, 100));
        let b = Arc::new(instance("2", "10.0.0.2", 8080, 100));
        let left: InstanceSnapshot = vec![a.clone(), a.clone(), b.clone()].into();
        let right: InstanceSnapshot = vec![a.clone(), b.clone(), b.clone()].into();

        assert!(
            !snapshots_equivalent(&left, &right),
            "重复次数不同必须判定为不等价"
        );
        assert!(
            snapshots_equivalent(&left, &left.clone()),
            "相同快照必须判定为等价"
        );
    }

    #[test]
    fn metadata_order_does_not_trigger_change() {
        let mut first = raw_one();
        first.get_mut("order").expect("测试数据必须存在")[0]
            .metadata
            .insert("a".to_string(), "1".to_string());
        first.get_mut("order").expect("测试数据必须存在")[0]
            .metadata
            .insert("b".to_string(), "2".to_string());
        let store = SnapshotStore::new(first);

        let mut second = raw_one();
        second.get_mut("order").expect("测试数据必须存在")[0]
            .metadata
            .insert("b".to_string(), "2".to_string());
        second.get_mut("order").expect("测试数据必须存在")[0]
            .metadata
            .insert("a".to_string(), "1".to_string());

        assert!(
            store.apply_all(second).is_empty(),
            "metadata 迭代顺序不同不应视为实例变化"
        );
    }
}
