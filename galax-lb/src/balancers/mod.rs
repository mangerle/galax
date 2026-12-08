pub mod least_connections;
pub mod p2c;
pub mod random;
pub mod round_robin;
pub mod weighted_random;
pub mod weighted_round_robin;

pub use least_connections::LeastConnectionsBalancer;
pub use p2c::PowerOfTwoChoicesBalancer;
pub use random::RandomBalancer;
pub use round_robin::RoundRobinBalancer;
pub use weighted_random::WeightedRandomBalancer;
pub use weighted_round_robin::WeightedRoundRobinBalancer;

use std::cmp::Ordering;

/// 比较两个实例的归一化加权负载（`active_conns / weight`），返回 `Ordering::Less` 表示实例 A 负载更低（更优）。
///
/// # 设计原理（Why）
/// - 使用 `u128` 交叉乘法 `conns_a * weight_b` vs `conns_b * weight_a` 替代浮点除法，
///   既避免整数溢出与浮点精度损失，又消除除法指令开销。
/// - 权重为 0 的实例视为无穷大负载，仅当全部实例权重均为 0 时才相互比较连接数。
/// - 当归一化负载相等（含双零连接）时，优先挑选权重更高的实例，保证异构机器冷启动阶段的容量倾斜。
#[inline]
pub(crate) fn compare_weighted_load(
    conns_a: usize,
    weight_a: u32,
    conns_b: usize,
    weight_b: u32,
) -> Ordering {
    match (weight_a > 0, weight_b > 0) {
        (true, true) => {
            let lhs = (conns_a as u128) * (weight_b as u128);
            let rhs = (conns_b as u128) * (weight_a as u128);
            lhs.cmp(&rhs).then_with(|| weight_b.cmp(&weight_a))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => conns_a.cmp(&conns_b),
    }
}
