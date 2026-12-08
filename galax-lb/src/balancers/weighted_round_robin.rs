use crate::load_balancer::{LoadBalancer, fast_random, new_random_state};
use arc_swap::ArcSwap;
use galax_discovery::ServiceInstance;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// 3. 平滑加权轮询负载均衡器 (SWRR)
///
/// 无锁实现:current_weight 按实例索引并行存储在 `Vec<AtomicI64>` 中,
/// 每次 choose 只做原子 fetch_add/fetch_sub,无任何互斥锁——旧实现每请求
/// 持全局 Mutex + 每实例 HashMap get_mut,同一服务的所有并发请求完全串行化,
/// 实例上千、QPS 上万时锁竞争显著。
///
/// 实例集变化(增删或顺序变化,SWRR 状态按索引对齐故顺序也敏感)时重建
/// 状态表:旧实例的余额随旧 Arc 一起释放,天然无泄漏;重建后余额清零,
/// 实例 churn 期间公平性重新收敛(旧实现修剪残留余额的语义一致)。
pub struct WeightedRoundRobinBalancer {
    /// 实例 id 快照 + 并行 current_weight 表,原子替换
    state: ArcSwap<WeightState>,
    /// 全零权重回退用的伪随机索引:须用 [`new_random_state`] 独立种子,
    /// 否则所有 WRR 实例从 0 起步会产出完全相同的回退调度序列
    /// (见 [`new_random_state`] 文档:从 0 起步的可预测性问题)。
    index: AtomicU64,
}

struct WeightState {
    /// 与 `instance_ids` 等长并行的 current_weight(AtomicI64 免锁更新)。
    weights: Vec<AtomicI64>,
    /// 构建时刻的实例 id 顺序快照,choose 时检测实例集变化。
    instance_ids: Vec<String>,
}

impl WeightedRoundRobinBalancer {
    pub fn new() -> Self {
        Self {
            state: ArcSwap::from_pointee(WeightState {
                weights: Vec::new(),
                instance_ids: Vec::new(),
            }),
            index: new_random_state(),
        }
    }

    /// 基于给定的 `WeightState` 快照执行一轮平滑加权轮询选择。
    ///
    /// 提取为独立方法以便在状态表重建后直接复用局部 `Arc` 完成选择，
    /// 彻底避免递归调用 `choose` 在多候选子集并发场景下引发的栈溢出风险。
    fn select_with_state(
        &self,
        state: &WeightState,
        instances: &[Arc<ServiceInstance>],
    ) -> Option<Arc<ServiceInstance>> {
        let mut total_weight = 0i64;
        let mut best: Option<usize> = None;
        let mut best_weight = i64::MIN;

        for (idx, inst) in instances.iter().enumerate() {
            let effective_weight = inst.weight as i64;
            total_weight += effective_weight;
            // fetch_add 返回旧值,加权重后即本实例当前轮余额(旧实现同一算式)
            let current_weight = state.weights[idx].fetch_add(effective_weight, Ordering::Relaxed)
                + effective_weight;

            if current_weight > best_weight {
                best_weight = current_weight;
                best = Some(idx);
            }
        }

        // 全零权重:所有实例 weight 均为 0 时 SWRR 退化为"永远选最后一个"。
        // 回退到均匀随机,与 WeightedRandomBalancer 的全零权重处理保持一致。
        if total_weight == 0 {
            let rand_idx = fast_random(&self.index, instances.len() as u64) as usize;
            return Some(instances[rand_idx].clone());
        }

        let idx = best.expect("实例列表非空时 best 必被至少一个实例命中");
        state.weights[idx].fetch_sub(total_weight, Ordering::Relaxed);
        Some(instances[idx].clone())
    }
}

impl Default for WeightedRoundRobinBalancer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancer for WeightedRoundRobinBalancer {
    fn choose(&self, instances: &[Arc<ServiceInstance>]) -> Option<Arc<ServiceInstance>> {
        if instances.is_empty() {
            return None;
        }

        let state = self.state.load();
        // 实例集变化检测:SWRR 状态按索引对齐,增删与顺序变化都须重建。
        // 比较为 O(N) 字符串比较,与旧实现每实例 HashMap 哈希的开销同级;
        // 稳定实例集(绝大多数请求)下比较全中,零重建。
        let unchanged = state.instance_ids.len() == instances.len()
            && state
                .instance_ids
                .iter()
                .zip(instances.iter())
                .all(|(id, inst)| id == &inst.instance_id);
        if unchanged {
            return self.select_with_state(&state, instances);
        }

        // 重建:全新零余额状态(实例集变化后旧余额不再有意义,重置更公平)。
        // 严禁在此处递归调用 self.choose:若上游同时存在多个过滤子集(如灰度/泳道),
        // 并发线程交替覆写 state 会导致无限递归栈溢出。直接使用局部 new_state 完成本轮选择。
        let new_state = Arc::new(WeightState {
            weights: instances.iter().map(|_| AtomicI64::new(0)).collect(),
            instance_ids: instances.iter().map(|i| i.instance_id.clone()).collect(),
        });
        self.state.store(Arc::clone(&new_state));
        self.select_with_state(&new_state, instances)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: &str) -> Arc<ServiceInstance> {
        Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight: 100,
            active_conns: Default::default(),
        })
    }

    #[test]
    fn test_state_prunes_stale_instances() {
        // 回归:状态表从不清理,实例 churn 时无界增长;且残留正余额的实例
        // 短暂下线后恢复会连续霸榜。实例集变化时状态表整体重建,旧 key 消亡。
        let lb = WeightedRoundRobinBalancer::new();
        let ab = vec![instance("a"), instance("b")];
        for _ in 0..20 {
            lb.choose(&ab);
        }
        assert_eq!(lb.state.load().instance_ids.len(), 2);

        // 实例换成 c:首次 choose 检测到集合变化即重建,仅剩 c 的条目
        let c = vec![instance("c")];
        lb.choose(&c);
        lb.choose(&c);
        let state = lb.state.load();
        assert_eq!(
            state.instance_ids.len(),
            1,
            "已下线实例 a/b 的残留状态应被清除"
        );
        assert_eq!(state.instance_ids[0], "c");
    }

    #[test]
    fn test_instance_order_change_rebuilds_state() {
        // 顺序变化也必须重建:SWRR 状态按索引对齐,顺序变化后旧索引的余额
        // 会落到错误的实例上。
        let lb = WeightedRoundRobinBalancer::new();
        let ab = vec![instance("a"), instance("b")];
        lb.choose(&ab);
        lb.choose(&ab);
        let ba = vec![instance("b"), instance("a")];
        lb.choose(&ba);
        let state = lb.state.load();
        assert_eq!(state.instance_ids, vec!["b".to_string(), "a".to_string()]);
        assert_eq!(state.weights.len(), 2);
    }

    #[test]
    fn test_weighted_distribution() {
        // 权重 3:1 的实例,500 轮后 a 的选次数应约为 b 的 3 倍(±15% 容差)
        let lb = WeightedRoundRobinBalancer::new();
        let a = Arc::new(ServiceInstance {
            instance_id: "a".to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight: 300,
            active_conns: Default::default(),
        });
        let b = Arc::new(ServiceInstance {
            instance_id: "b".to_string(),
            service_name: "test".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8081,
            metadata: Default::default(),
            weight: 100,
            active_conns: Default::default(),
        });
        let instances = vec![a, b];
        let mut a_count = 0usize;
        for _ in 0..500 {
            if lb.choose(&instances).unwrap().instance_id == "a" {
                a_count += 1;
            }
        }
        let b_count = 500 - a_count;
        let ratio = a_count as f64 / b_count as f64;
        assert!(
            (2.4..=3.6).contains(&ratio),
            "权重 3:1 的选次比应接近 3,实际 {ratio} (a={a_count}, b={b_count})"
        );
    }

    #[test]
    fn test_concurrent_disjoint_subsets_no_stack_overflow() {
        // 回归:多路由/泳道过滤产生不同候选子集并发调用 choose 时,不得递归重入导致栈溢出。
        let lb = Arc::new(WeightedRoundRobinBalancer::new());
        let handles: Vec<_> = (0..4)
            .map(|tid| {
                let lb = Arc::clone(&lb);
                std::thread::spawn(move || {
                    let subset = if tid % 2 == 0 {
                        vec![instance("a"), instance("b")]
                    } else {
                        vec![instance("b"), instance("c")]
                    };
                    for _ in 0..5000 {
                        let picked = lb.choose(&subset).expect("非空子集应返回实例");
                        if tid % 2 == 0 {
                            assert!(
                                picked.instance_id == "a" || picked.instance_id == "b",
                                "应仅返回子集 A 实例"
                            );
                        } else {
                            assert!(
                                picked.instance_id == "b" || picked.instance_id == "c",
                                "应仅返回子集 B 实例"
                            );
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("并发测试线程不应 panic 或栈溢出");
        }
    }
}
