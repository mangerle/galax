use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 线程局部 PRNG 种子发号器。
///
/// 仅在每个工作线程首次访问 TLS 时原子递增一次，确保不同线程拥有
/// 互不相关的初始状态序列，热路径零原子竞争。
static THREAD_SEED_SEQ: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static TLS_RNG_STATE: Cell<u64> = Cell::new(init_thread_seed());
}

/// SplitMix64 混淆函数：将线性递增的种子与时间戳充分扩散为均匀 64 位非零状态。
#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn init_thread_seed() -> u64 {
    let seq = THREAD_SEED_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x517C_C1B7_2722_0A95);
    let mixed = splitmix64(seq ^ nanos);
    // xorshift64* 的唯一不动点为 0，必须保证初始状态非零
    if mixed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        mixed
    }
}

/// 推进状态并生成均匀分布的 64 位伪随机数（xorshift64* 算法）。
#[inline]
fn xorshift64_star(state: &Cell<u64>) -> u64 {
    let mut x = state.get();
    if x == 0 {
        x = init_thread_seed();
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    state.set(x);
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// 生成 `[0, u64::MAX]` 范围内的均匀 64 位伪随机数。
#[inline]
pub(crate) fn next_u64() -> u64 {
    TLS_RNG_STATE.with(xorshift64_star)
}

/// 零锁、零堆分配、无缓存行竞争的线程局部高速随机索引发生器。
///
/// # 设计原理（Why）
/// - **线程局部状态**：相比全局共享 `AtomicU64` + CAS 循环，多核高并发下
///   彻底消除缓存行乒乓（Cache Line Bouncing）与 CAS 自旋重试。
/// - **Lemire 无除法区间映射**：使用 `((r as u128 * limit as u128) >> 64) as u64`
///   替代 64 位取模 `%`，消除整数除法指令延迟，同时保留完整的 64 位取值域，
///   确保加权随机总权重超过 `2^32` 时尾部实例不会被饿死。
#[inline]
pub(crate) fn fast_random(limit: u64) -> u64 {
    if limit <= 1 {
        return 0;
    }
    let r = next_u64();
    ((r as u128 * limit as u128) >> 64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fast_random_edge_cases_and_distribution() {
        assert_eq!(fast_random(0), 0);
        assert_eq!(fast_random(1), 0);

        let mut seen = [false; 5];
        for _ in 0..2000 {
            let v = fast_random(5) as usize;
            assert!(v < 5);
            seen[v] = true;
        }
        assert!(seen.iter().all(|s| *s), "limit=5 的采样应覆盖全部取值");
    }

    #[test]
    fn test_next_u64_reaches_high_range() {
        let mut max_seen = 0u64;
        for _ in 0..10_000 {
            max_seen = max_seen.max(next_u64());
        }
        assert!(
            max_seen > u32::MAX as u64,
            "64 位 PRNG 必须覆盖 u64 高半区，当前最大 {max_seen}"
        );
    }

    #[test]
    fn test_per_thread_sequences_differ() {
        let h1 = std::thread::spawn(|| (0..8).map(|_| next_u64()).collect::<Vec<_>>());
        let h2 = std::thread::spawn(|| (0..8).map(|_| next_u64()).collect::<Vec<_>>());
        let s1 = h1.join().expect("线程 1 不应 panic");
        let s2 = h2.join().expect("线程 2 不应 panic");
        assert_ne!(s1, s2, "不同线程的随机序列必须相互独立");
    }
}
