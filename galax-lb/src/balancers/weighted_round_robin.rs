use crate::balancers::SnapshotCache;
use crate::load_balancer::LoadBalancer;
use crate::rng::fast_random;
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 预计算平滑调度表长度上限：超过此上限时按最大权重等比缩放到 4096 以内，
/// 控制单表内存不超过 16KB（`Vec<u32>`）。
const MAX_SCHEDULE_LEN: usize = 4096;

struct WrrSchedule {
    /// 预计算完成的平滑加权轮询索引序列（O(1) 游标取模读取）
    schedule: Vec<usize>,
    cursor: AtomicUsize,
}

impl WrrSchedule {
    fn build(instances: &[Arc<ServiceInstance>]) -> Self {
        let weights = normalize_weights(instances);
        let total: usize = weights.iter().sum();
        if total == 0 {
            return Self {
                schedule: Vec::new(),
                cursor: AtomicUsize::new(0),
            };
        }

        // 在构建期运行一次标准 Nginx SWRR 序列生成，热路径无需再遍历与原子加减
        let mut current = vec![0i64; instances.len()];
        let mut schedule = Vec::with_capacity(total);
        let total_i64 = total as i64;

        for _ in 0..total {
            let mut best_idx = 0usize;
            let mut best_weight = i64::MIN;
            for (idx, &w) in weights.iter().enumerate() {
                current[idx] += w as i64;
                if current[idx] > best_weight {
                    best_weight = current[idx];
                    best_idx = idx;
                }
            }
            current[best_idx] -= total_i64;
            schedule.push(best_idx);
        }

        Self {
            schedule,
            cursor: AtomicUsize::new(0),
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// 对原始权重做 GCD 约分与上限缩放，避免 `[100, 300]` 或超大权重生成过长调度表。
fn normalize_weights(instances: &[Arc<ServiceInstance>]) -> Vec<usize> {
    let common_divisor = instances
        .iter()
        .map(|i| i.weight as u64)
        .filter(|&w| w > 0)
        .reduce(gcd)
        .unwrap_or(1)
        .max(1);

    let reduced: Vec<u64> = instances
        .iter()
        .map(|i| (i.weight as u64) / common_divisor)
        .collect();
    let total: u64 = reduced.iter().sum();
    if total == 0 {
        return vec![0; instances.len()];
    }
    if total <= MAX_SCHEDULE_LEN as u64 {
        return reduced.into_iter().map(|w| w as usize).collect();
    }

    reduced
        .into_iter()
        .map(|w| {
            if w == 0 {
                0
            } else {
                ((w as u128 * MAX_SCHEDULE_LEN as u128) / total as u128).max(1) as usize
            }
        })
        .collect()
}

/// 3. 平滑加权轮询负载均衡器 (Precomputed SWRR)
///
/// # 设计原理（Why）
/// - **构建期预计算 + 热路径 O(1)**：利用 GCD 约分后在构建期一次生成完整平滑轮询序列，
///   热路径仅需单次 `AtomicUsize::fetch_add(1)` 取索引，彻底消除每请求 O(N) 原子写循环与多核伪共享。
/// - **多子集隔离**：基于 [`SnapshotCache`] 按 `(instance_id, weight)` 指纹缓存调度表，
///   灰度/泳道过滤出不同候选子集并发请求时互不覆写，不再出现频繁重建导致的首轮流量倾斜。
pub struct WeightedRoundRobinBalancer {
    cache: SnapshotCache<WrrSchedule>,
}

impl WeightedRoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            cache: SnapshotCache::new(),
        }
    }
}

impl Default for WeightedRoundRobinBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for WeightedRoundRobinBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        self.choose_versioned(instances, None, None)
    }

    fn choose_versioned(
        &self,
        instances: &[Arc<ServiceInstance>],
        _key: Option<&[u8]>,
        snapshot_version: Option<u64>,
    ) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }
        let entry = self
            .cache
            .get_or_build(instances, snapshot_version, WrrSchedule::build);
        if entry.schedule.is_empty() {
            let rand_idx = fast_random(instances.len() as u64) as usize;
            return Some(instances[rand_idx].clone());
        }
        let cursor = entry.cursor.fetch_add(1, Ordering::Relaxed);
        let idx = entry.schedule[cursor % entry.schedule.len()];
        Some(instances[idx].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: &str, weight: u32) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight,
            active_conns: Default::default(),
        })
    }

    #[test]
    fn test_weighted_distribution_and_smoothness() {
        let lb = WeightedRoundRobinBalancer::new();
        let instances = vec![instance("a", 300), instance("b", 100)];
        let mut a_count = 0usize;
        let mut seq = Vec::with_capacity(8);
        for i in 0..500 {
            let picked = lb.choose(&instances).unwrap();
            if i < 8 {
                seq.push(picked.instance_id.clone());
            }
            if picked.instance_id == "a" {
                a_count += 1;
            }
        }
        let b_count = 500 - a_count;
        assert_eq!(a_count, 375, "3:1 权重 500 轮应精确命中 375 次");
        assert_eq!(b_count, 125);
        // 平滑性：前 4 轮内必然出现过 b，不会连续 3 次全是 a 再出 b
        assert!(seq[..4].contains(&"b".to_string()));
    }

    #[test]
    fn test_concurrent_disjoint_subsets_preserve_schedules() {
        let lb = Arc::new(WeightedRoundRobinBalancer::new());
        let handles: Vec<_> = (0..4)
            .map(|tid| {
                let lb = Arc::clone(&lb);
                std::thread::spawn(move || {
                    let subset = if tid % 2 == 0 {
                        vec![instance("a", 100), instance("b", 100)]
                    } else {
                        vec![instance("b", 100), instance("c", 100)]
                    };
                    for _ in 0..5000 {
                        let picked = lb.choose(&subset).expect("非空子集应返回实例");
                        if tid % 2 == 0 {
                            assert!(picked.instance_id == "a" || picked.instance_id == "b");
                        } else {
                            assert!(picked.instance_id == "b" || picked.instance_id == "c");
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("并发测试线程不应 panic");
        }
    }

    #[test]
    fn test_huge_weights_scaled_within_bounds() {
        let lb = WeightedRoundRobinBalancer::new();
        let instances = vec![instance("a", 3_000_000_000), instance("b", 1_000_000_000)];
        let mut a_count = 0usize;
        for _ in 0..400 {
            if lb.choose(&instances).unwrap().instance_id == "a" {
                a_count += 1;
            }
        }
        assert_eq!(a_count, 300);
    }
}
