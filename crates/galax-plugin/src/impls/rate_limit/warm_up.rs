//! 冷启动预热令牌桶（Warm Up）限流器。
//!
//! # 设计原理（Why）
//! - 初始以冷状态启动（`tokens = 1.0.min(capacity)`、`warm_ms = 0`），避免冷启动瞬时打满 `capacity`；
//! - 持续流量下有效补充速率从 `refill_rate / cold_factor` 线性爬升至 `refill_rate`；
//! - 桶回满且持续空闲时，`warm_ms` 按空闲时长平滑冷却归零，下一次冷启动重新触发预热；
//! - 与 Redis 端 `TOKEN_BUCKET_WARM_UP_LUA` 采用完全一致的浮点毫秒公式，保障单机与集群行为对齐。

use std::time::Instant;

use parking_lot::Mutex;

use super::limiter::RateLimitDecision;

#[derive(Clone, Copy)]
struct WarmUpParams {
    capacity: f64,
    max_rate: f64,
    cold_rate: f64,
    warm_up_ms: f64,
}

impl WarmUpParams {
    fn new(capacity: u32, refill_rate: u32, warm_up_secs: u64, cold_factor: u32) -> Self {
        let max_rate = f64::from(refill_rate);
        let cold_rate = (max_rate / f64::from(cold_factor.max(2))).max(0.001);
        let warm_up_ms = (warm_up_secs.max(1) as f64) * 1000.0;
        Self {
            capacity: f64::from(capacity),
            max_rate,
            cold_rate,
            warm_up_ms,
        }
    }

    #[inline]
    fn current_rate(&self, warm_ms: f64) -> f64 {
        let ratio = (warm_ms / self.warm_up_ms).clamp(0.0, 1.0);
        self.cold_rate + (self.max_rate - self.cold_rate) * ratio
    }
}

struct WarmUpState {
    tokens: f64,
    warm_ms: f64,
    last_ts: Instant,
}

/// 线程安全的冷启动预热令牌桶限流器。
pub struct WarmUpTokenBucketLimiter {
    params: WarmUpParams,
    state: Mutex<WarmUpState>,
}

impl WarmUpTokenBucketLimiter {
    /// 创建一个冷启动预热令牌桶（初始仅允许最小冷启动请求，无初始满桶突发）。
    pub fn new(capacity: u32, refill_rate: u32, warm_up_secs: u64, cold_factor: u32) -> Self {
        let params = WarmUpParams::new(capacity, refill_rate, warm_up_secs, cold_factor);
        Self::with_params_at(params, Instant::now())
    }

    fn with_params_at(params: WarmUpParams, now: Instant) -> Self {
        Self {
            params,
            state: Mutex::new(WarmUpState {
                tokens: params.capacity.min(1.0),
                warm_ms: 0.0,
                last_ts: now,
            }),
        }
    }

    pub(super) fn try_acquire(&self) -> RateLimitDecision {
        self.try_acquire_at(Instant::now(), 1.0)
    }

    /// 按显式时刻与消耗量执行预热判定（供单元测试使用确定性时钟）。
    fn try_acquire_at(&self, now: Instant, cost: f64) -> RateLimitDecision {
        let p = self.params;
        let mut st = self.state.lock();
        let elapsed_ms = now.saturating_duration_since(st.last_ts).as_secs_f64() * 1000.0;
        if elapsed_ms > 0.0 {
            let rate = p.current_rate(st.warm_ms);
            let added = elapsed_ms * rate / 1000.0;
            if st.tokens + added >= p.capacity {
                let needed = (p.capacity - st.tokens).max(0.0);
                let fill_ms = if rate > 0.0 {
                    needed * 1000.0 / rate
                } else {
                    0.0
                };
                let idle_ms = (elapsed_ms - fill_ms).max(0.0);
                st.tokens = p.capacity;
                // 回满前的活跃区间推进预热，回满后的空闲区间平滑冷却。
                st.warm_ms = (st.warm_ms + fill_ms - idle_ms).clamp(0.0, p.warm_up_ms);
            } else {
                st.tokens += added;
                st.warm_ms = (st.warm_ms + elapsed_ms).min(p.warm_up_ms);
            }
            st.last_ts = now;
        }

        let effective_rate = p.current_rate(st.warm_ms);
        if st.tokens >= cost {
            st.tokens -= cost;
            RateLimitDecision::Allowed
        } else {
            let deficit = cost - st.tokens;
            let retry_after_ms = (deficit * 1000.0 / effective_rate).ceil().max(1.0) as u64;
            RateLimitDecision::Denied {
                retry_after_ms: Some(retry_after_ms),
            }
        }
    }

    pub(super) fn new_instance(&self) -> Self {
        Self::with_params_at(self.params, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn warm_up_starts_cold_without_full_burst_and_ramps_up() {
        let now = Instant::now();
        // 满额 100 QPS，cold_factor=4 => 初始 25 QPS（40ms/令牌），预热 10s
        let limiter =
            WarmUpTokenBucketLimiter::with_params_at(WarmUpParams::new(10, 100, 10, 4), now);
        assert_eq!(limiter.try_acquire_at(now, 1.0), RateLimitDecision::Allowed);
        // 冷启动不得一次性放行满桶 10 个请求，第 2 次必须按冷速率提示约 40ms
        assert_eq!(
            limiter.try_acquire_at(now, 1.0),
            RateLimitDecision::Denied {
                retry_after_ms: Some(40)
            }
        );

        // 持续高负载推进至预热完成（每 10ms 发送一次请求，使桶保持活跃消耗而不进入空闲冷却）
        let mut t = now;
        for _ in 0..1100 {
            t += Duration::from_millis(10);
            let _ = limiter.try_acquire_at(t, 1.0);
        }
        // 确认已达到热态（warm_ms == warm_up_ms，有效速率等于满额 100 QPS）
        let warm_ms = limiter.state.lock().warm_ms;
        assert!(
            warm_ms >= 9999.0,
            "持续活跃后应进入热态，实际 warm_ms={warm_ms}"
        );
        assert!(
            (limiter.params.current_rate(warm_ms) - 100.0).abs() < 1e-6,
            "预热完成后有效速率应达到满额 100 QPS"
        );
        // 耗尽当前令牌后（含小数余量），等待 10ms 必须按满额速率恢复放行
        while limiter.try_acquire_at(t, 1.0) == RateLimitDecision::Allowed {}
        match limiter.try_acquire_at(t, 1.0) {
            RateLimitDecision::Denied {
                retry_after_ms: Some(ms),
            } => assert!(
                (1..=10).contains(&ms),
                "热态拒绝重试提示应在 1..=10ms 内，实际 {ms}ms"
            ),
            other => panic!("期望热态拒绝，实际 {other:?}"),
        }
        assert_eq!(
            limiter.try_acquire_at(t + Duration::from_millis(10), 1.0),
            RateLimitDecision::Allowed,
            "热态等待满 10ms（1 个满额令牌周期）后必须恢复放行"
        );
    }

    #[test]
    fn warm_up_cools_down_after_prolonged_idle() {
        let now = Instant::now();
        let limiter =
            WarmUpTokenBucketLimiter::with_params_at(WarmUpParams::new(2, 100, 5, 4), now);
        // 手动置热态，随后长时间空闲 20s 应完全冷却回 0
        limiter.state.lock().warm_ms = 5000.0;
        let idle_later = now + Duration::from_secs(20);
        let _ = limiter.try_acquire_at(idle_later, 1.0);
        assert_eq!(
            limiter.state.lock().warm_ms,
            0.0,
            "长时间空闲后预热进度应平滑冷却回冷态"
        );
    }
}
