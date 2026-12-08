use crate::balancers::SnapshotCache;
use crate::load_balancer::LoadBalancer;
use crate::rng::fast_random;
use galax_discovery::ServiceInstance;
use std::sync::Arc;

/// 每个基础权重单位对应的基准虚拟节点数。
///
/// 160 个虚拟节点在标准 Ketama 环上可将标准差控制在约 5% 以内，
/// 同时保持环大小可控（100 实例约 16000 点，二分查找仅 ~14 次比较）。
const BASE_VIRTUAL_NODES: usize = 160;
const MAX_VIRTUAL_NODES_PER_INSTANCE: usize = 640;
const MIN_VIRTUAL_NODES_PER_INSTANCE: usize = 16;

struct RingNode {
    hash: u64,
    instance_idx: usize,
}

struct KetamaRing {
    nodes: Vec<RingNode>,
}

impl KetamaRing {
    fn build(instances: &[Arc<ServiceInstance>]) -> Self {
        let total_weight: u64 = instances.iter().map(|i| i.weight as u64).sum();
        let count = instances.len();
        let mut nodes = Vec::with_capacity(count * BASE_VIRTUAL_NODES);

        for (idx, inst) in instances.iter().enumerate() {
            if total_weight > 0 && inst.weight == 0 {
                continue;
            }
            let vnodes = if total_weight == 0 {
                BASE_VIRTUAL_NODES
            } else {
                let scaled = ((inst.weight as u128 * count as u128 * BASE_VIRTUAL_NODES as u128)
                    / total_weight as u128) as usize;
                scaled.clamp(
                    MIN_VIRTUAL_NODES_PER_INSTANCE,
                    MAX_VIRTUAL_NODES_PER_INSTANCE,
                )
            };

            for v in 0..vnodes {
                let h = hash_vnode(&inst.instance_id, v);
                nodes.push(RingNode {
                    hash: h,
                    instance_idx: idx,
                });
            }
        }

        nodes.sort_unstable_by_key(|n| n.hash);
        Self { nodes }
    }

    fn pick(&self, key: &[u8]) -> Option<usize> {
        if self.nodes.is_empty() {
            return None;
        }
        let target = fnv1a_64(key);
        let pos = self.nodes.partition_point(|n| n.hash < target);
        let ring_idx = if pos >= self.nodes.len() { 0 } else { pos };
        Some(self.nodes[ring_idx].instance_idx)
    }
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    // SplitMix 尾混淆，改善短键（如 IPv4 字符串）在环上的雪崩分布
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

#[inline]
fn hash_vnode(instance_id: &str, vnode_idx: usize) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in instance_id.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for b in (vnode_idx as u64).to_le_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

/// 7. 一致性哈希负载均衡器 (Ketama Virtual Node Ring)
///
/// 按 `(instance_id, weight)` 指纹缓存虚拟节点环，支持按权重分配虚拟节点数，
/// 节点扩缩容时仅迁移约 `1/N` 的键；未传入 `key` 时回落为均匀随机挑选。
pub struct ConsistentHashBalancer {
    cache: SnapshotCache<KetamaRing>,
}

impl ConsistentHashBalancer {
    pub fn new() -> Self {
        Self {
            cache: SnapshotCache::new(),
        }
    }
}

impl Default for ConsistentHashBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for ConsistentHashBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        self.choose_with_key(instances, None)
    }

    fn choose_with_key(
        &self,
        instances: &[Arc<ServiceInstance>],
        key: Option<&[u8]>,
    ) -> Option<Arc<ServiceInstance>> {
        self.choose_versioned(instances, key, None)
    }

    fn choose_versioned(
        &self,
        instances: &[Arc<ServiceInstance>],
        key: Option<&[u8]>,
        snapshot_version: Option<u64>,
    ) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        let Some(hash_key) = key.filter(|k| !k.is_empty()) else {
            let idx = fast_random(instances.len() as u64) as usize;
            return Some(instances[idx].clone());
        };
        let ring = self
            .cache
            .get_or_build(instances, snapshot_version, KetamaRing::build);
        ring.pick(hash_key).map(|idx| instances[idx].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(id: &str, weight: u32) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight,
            active_conns: Default::default(),
        })
    }

    #[test]
    fn test_consistent_hash_pins_same_key_to_same_instance() {
        let lb = ConsistentHashBalancer::new();
        let list = vec![inst("a", 100), inst("b", 100), inst("c", 100)];
        let first = lb.choose_with_key(&list, Some(b"10.0.0.42")).unwrap();
        for _ in 0..50 {
            let picked = lb.choose_with_key(&list, Some(b"10.0.0.42")).unwrap();
            assert_eq!(picked.instance_id, first.instance_id);
        }
    }

    #[test]
    fn test_consistent_hash_minimal_remapping_on_node_removal() {
        let lb = ConsistentHashBalancer::new();
        let full = vec![
            inst("n1", 100),
            inst("n2", 100),
            inst("n3", 100),
            inst("n4", 100),
        ];
        let reduced = vec![inst("n1", 100), inst("n2", 100), inst("n4", 100)];

        let mut unchanged = 0usize;
        let total = 500;
        for i in 0..total {
            let key = format!("user-{i}");
            let a = lb.choose_with_key(&full, Some(key.as_bytes())).unwrap();
            let b = lb.choose_with_key(&reduced, Some(key.as_bytes())).unwrap();
            if a.instance_id != "n3" && a.instance_id == b.instance_id {
                unchanged += 1;
            }
        }
        assert!(
            unchanged > 300,
            "移除 1 个节点后，未命中该节点的键应绝大多数保持不变，实际={unchanged}"
        );
    }
}
